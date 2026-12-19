pub mod beatrice;

use std::collections::{HashMap, VecDeque};
#[cfg(target_os = "android")]
use std::ffi::CString;
use std::io::{Error as IoError, ErrorKind, Read};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread;
use std::time::Instant;

use edge_tts_rust::{EdgeTtsClient, SpeakOptions, SynthesisEvent};
use futures_util::StreamExt;
use jni::JNIEnv;
use jni::objects::{JByteArray, JClass, JString};
use jni::sys::{jbyteArray, jint, jstring};
use std::convert::TryInto;
use minimp3::{Decoder as Mp3Decoder, Error as Mp3Error};
use once_cell::sync::Lazy;
use opus::{Channels, Decoder as OpusDecoder};
use tokio::runtime::{Builder, Runtime};
use webm_iterable::WebmIterator;
use webm_iterable::matroska_spec::{Block, MatroskaSpec, SimpleBlock};

type SessionMap = HashMap<String, Arc<SynthesisSession>>;

static SESSIONS: Lazy<Mutex<SessionMap>> = Lazy::new(|| Mutex::new(HashMap::new()));
static TOKIO_RUNTIME: Lazy<Runtime> = Lazy::new(|| {
    Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("tokio runtime initialization failed")
});
static EDGE_TTS_CLIENT: Lazy<Result<EdgeTtsClient, String>> =
    Lazy::new(|| EdgeTtsClient::new().map_err(|error| error.to_string()));

#[cfg(target_os = "android")]
const ANDROID_LOG_INFO: i32 = 4;
#[cfg(target_os = "android")]
const ANDROID_LOG_ERROR: i32 = 6;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AudioCodec {
    WebmOpus,
    Mp3,
}

struct ChunkBuffer {
    chunks: VecDeque<Vec<u8>>,
    front_offset: usize,
}

struct PcmState {
    data: ChunkBuffer,
    finished: bool,
    error: Option<String>,
}

struct AudioState {
    data: ChunkBuffer,
    closed: bool,
    error: Option<String>,
}

struct AudioBuffer {
    state: Mutex<AudioState>,
    condvar: Condvar,
}

struct SynthesisSession {
    pcm_state: Mutex<PcmState>,
    pcm_condvar: Condvar,
    stopped: Arc<AtomicBool>,
}

struct BlockingAudioReader {
    buffer: Arc<AudioBuffer>,
    stopped: Arc<AtomicBool>,
}

impl ChunkBuffer {
    fn new() -> Self {
        Self {
            chunks: VecDeque::new(),
            front_offset: 0,
        }
    }

    fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    fn push_copy(&mut self, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.chunks.push_back(bytes.to_vec());
        }
    }

    fn read_into(&mut self, buf: &mut [u8]) -> usize {
        let mut written = 0;
        while written < buf.len() {
            let Some(chunk) = self.chunks.front_mut() else {
                break;
            };
            let available = chunk.len().saturating_sub(self.front_offset);
            let copy_len = (buf.len() - written).min(available);
            buf[written..written + copy_len]
                .copy_from_slice(&chunk[self.front_offset..self.front_offset + copy_len]);
            written += copy_len;
            self.front_offset += copy_len;
            if self.front_offset == chunk.len() {
                self.chunks.pop_front();
                self.front_offset = 0;
            }
        }
        written
    }

    fn take_chunk(&mut self, max_bytes: usize) -> Option<Vec<u8>> {
        let chunk = self.chunks.front_mut()?;
        let available = chunk.len().saturating_sub(self.front_offset);
        if self.front_offset == 0 && available <= max_bytes {
            return self.chunks.pop_front();
        }

        let copy_len = available.min(max_bytes);
        let bytes = chunk[self.front_offset..self.front_offset + copy_len].to_vec();
        self.front_offset += copy_len;
        if self.front_offset == chunk.len() {
            self.chunks.pop_front();
            self.front_offset = 0;
        }
        Some(bytes)
    }
}

impl AudioBuffer {
    fn new() -> Self {
        Self {
            state: Mutex::new(AudioState {
                data: ChunkBuffer::new(),
                closed: false,
                error: None,
            }),
            condvar: Condvar::new(),
        }
    }

    fn push(&self, bytes: &[u8]) {
        let mut state = self.state.lock().expect("audio state poisoned");
        state.data.push_copy(bytes);
        self.condvar.notify_all();
    }

    fn close(&self) {
        let mut state = self.state.lock().expect("audio state poisoned");
        state.closed = true;
        self.condvar.notify_all();
    }

    fn fail(&self, error: String) {
        log_error(&format!("AudioBuffer failed: {error}"));
        let mut state = self.state.lock().expect("audio state poisoned");
        state.error = Some(error);
        state.closed = true;
        self.condvar.notify_all();
    }

    fn peek_format(&self, stopped: &AtomicBool) -> Result<AudioCodec, String> {
        let mut state = self.state.lock().expect("audio state poisoned");
        loop {
            if stopped.load(Ordering::SeqCst) {
                return Ok(AudioCodec::WebmOpus);
            }
            if let Some(error) = state.error.clone() {
                return Err(error);
            }
            if let Some(chunk) = state.data.chunks.front() {
                let available = chunk.len().saturating_sub(state.data.front_offset);
                if available >= 4 {
                    let offset = state.data.front_offset;
                    if &chunk[offset..offset + 4] == &[0x1A, 0x45, 0xDF, 0xA3] {
                        return Ok(AudioCodec::WebmOpus);
                    } else {
                        return Ok(AudioCodec::Mp3);
                    }
                }
            }
            if state.closed {
                return Ok(AudioCodec::WebmOpus);
            }
            state = self.condvar.wait(state).expect("audio condvar poisoned");
        }
    }
}

impl Read for BlockingAudioReader {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let mut state = self.buffer.state.lock().expect("audio state poisoned");
        loop {
            if self.stopped.load(Ordering::SeqCst) {
                return Ok(0);
            }
            if let Some(error) = state.error.clone() {
                return Err(IoError::new(ErrorKind::Other, error));
            }
            if !state.data.is_empty() {
                let read_len = state.data.read_into(buf);
                return Ok(read_len);
            }
            if state.closed {
                return Ok(0);
            }
            state = self
                .buffer
                .condvar
                .wait(state)
                .expect("audio condvar poisoned");
        }
    }
}

impl SynthesisSession {
    fn new() -> Self {
        Self {
            pcm_state: Mutex::new(PcmState {
                data: ChunkBuffer::new(),
                finished: false,
                error: None,
            }),
            pcm_condvar: Condvar::new(),
            stopped: Arc::new(AtomicBool::new(false)),
        }
    }

    fn push_pcm(&self, bytes: &[u8]) {
        let mut state = self.pcm_state.lock().expect("pcm state poisoned");
        state.data.push_copy(bytes);
        self.pcm_condvar.notify_all();
    }

    fn finish(&self) {
        let mut state = self.pcm_state.lock().expect("pcm state poisoned");
        state.finished = true;
        self.pcm_condvar.notify_all();
    }

    fn fail(&self, error: String) {
        log_error(&format!("SynthesisSession failed: {error}"));
        let mut state = self.pcm_state.lock().expect("pcm state poisoned");
        state.error = Some(error);
        state.finished = true;
        self.pcm_condvar.notify_all();
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.finish();
    }

    fn last_error(&self) -> Option<String> {
        self.pcm_state
            .lock()
            .expect("pcm state poisoned")
            .error
            .clone()
    }

    fn read_pcm(&self, max_bytes: usize) -> Option<Vec<u8>> {
        let mut state = self.pcm_state.lock().expect("pcm state poisoned");
        loop {
            if !state.data.is_empty() {
                return state.data.take_chunk(max_bytes);
            }
            if state.finished || self.stopped.load(Ordering::SeqCst) {
                return None;
            }
            state = self.pcm_condvar.wait(state).expect("pcm condvar poisoned");
        }
    }
}

fn session(request_id: &str) -> Option<Arc<SynthesisSession>> {
    SESSIONS
        .lock()
        .expect("session map poisoned")
        .get(request_id)
        .cloned()
}

fn insert_session(request_id: String, session: Arc<SynthesisSession>) -> Result<(), String> {
    let mut sessions = SESSIONS.lock().expect("session map poisoned");
    if sessions.contains_key(&request_id) {
        return Err("duplicate request id".to_owned());
    }
    sessions.insert(request_id, session);
    Ok(())
}

fn remove_session(request_id: &str) -> Option<Arc<SynthesisSession>> {
    SESSIONS
        .lock()
        .expect("session map poisoned")
        .remove(request_id)
}

fn shared_client() -> Result<&'static EdgeTtsClient, String> {
    EDGE_TTS_CLIENT.as_ref().map_err(Clone::clone)
}

#[derive(Debug, Clone, serde::Deserialize)]
pub struct BeatriceConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default)]
    pub model_path: String,
    #[serde(default)]
    pub speaker_id: u32,
    #[serde(default)]
    pub pitch_shift: f64,
    #[serde(default)]
    pub formant_shift: f64,
    #[serde(default = "default_average_source_pitch")]
    pub average_source_pitch: f64,
    #[serde(default = "default_intonation_intensity")]
    pub intonation_intensity: f64,
    #[serde(default)]
    pub pitch_correction: f64,
    #[serde(default)]
    pub pitch_correction_type: i32,
    #[serde(default = "default_min_source_pitch")]
    pub min_source_pitch: f64,
    #[serde(default = "default_max_source_pitch")]
    pub max_source_pitch: f64,
    #[serde(default)]
    pub vq_num_neighbors: i32,
}

fn default_average_source_pitch() -> f64 { 52.0 }
fn default_intonation_intensity() -> f64 { 1.0 }
fn default_min_source_pitch() -> f64 { 33.125 }
fn default_max_source_pitch() -> f64 { 80.875 }

/// Smooth C^1 soft saturation curve to prevent harsh integer clipping on transient consonants / sibilants.
/// Linear and 100% bit-exact transparent in [-0.75, 0.75], asymptotically smoothly saturating towards 1.0 above.
/// Multiplied by 31500.0 to guarantee a safe 0.35dB headroom.
#[inline]
fn float_to_pcm16_soft(sample: f32) -> i16 {
    let x = sample;
    let limited = if x > 0.75 {
        0.75 + (x - 0.75) / (1.0 + (x - 0.75).powi(2)).sqrt() * 0.25
    } else if x < -0.75 {
        -0.75 + (x + 0.75) / (1.0 + (x + 0.75).powi(2)).sqrt() * 0.25
    } else {
        x
    };
    (limited * 31500.0).clamp(-32768.0, 32767.0) as i16
}

const OUTPUT_SAMPLE_RATE_HZ: u32 = 48_000;
const MIN_SENTENCE_PAUSE_MS: u32 = 50;
const MAX_SENTENCE_PAUSE_MS: u32 = 800;
/// ~-46 dBFS: above decoder dither/ringing, below audible speech onset.
const SILENCE_THRESHOLD: i16 = 164;
/// Keep a short natural head around speech so trimmed edges do not click.
const LEADING_SILENCE_MS: u32 = 20;

fn samples_for_ms(sample_rate_hz: u32, milliseconds: u32) -> usize {
    (sample_rate_hz as u64 * milliseconds as u64 / 1000) as usize
}

/// A non-positive value disables custom pause handling and passes Edge TTS PCM through unchanged.
fn normalize_sentence_pause_ms(sentence_pause_ms: jint) -> u32 {
    if sentence_pause_ms <= 0 {
        0
    } else {
        sentence_pause_ms.clamp(MIN_SENTENCE_PAUSE_MS as jint, MAX_SENTENCE_PAUSE_MS as jint) as u32
    }
}

/// Streaming PCM16 silence trimmer for Edge TTS output.
///
/// Edge Read Aloud adds roughly 0.15-0.2s of leading silence and ~0.8s of
/// trailing silence to every synthesis request. Android TTS clients such as
/// Librera often synthesize sentence-by-sentence, so playing that PCM verbatim
/// creates an excessive pause after every full stop. This trimmer keeps a short
/// head pad, ensures the configured sentence pause at the tail, and caps long
/// internal silences to the same configured pause without buffering the whole utterance.
struct PcmSilenceTrimmer {
    silence_threshold: i16,
    leading_pad_samples: usize,
    trailing_pad_samples: usize,
    max_internal_silence_samples: usize,
    pending_silence: Vec<i16>,
    has_speech: bool,
}

impl PcmSilenceTrimmer {
    fn new(sample_rate_hz: u32, sentence_pause_ms: u32) -> Self {
        let sentence_pause_ms =
            sentence_pause_ms.clamp(MIN_SENTENCE_PAUSE_MS, MAX_SENTENCE_PAUSE_MS);
        let sentence_pause_samples = samples_for_ms(sample_rate_hz, sentence_pause_ms);
        Self {
            silence_threshold: SILENCE_THRESHOLD,
            leading_pad_samples: samples_for_ms(sample_rate_hz, LEADING_SILENCE_MS),
            trailing_pad_samples: sentence_pause_samples,
            max_internal_silence_samples: sentence_pause_samples,
            pending_silence: Vec::with_capacity(sentence_pause_samples),
            has_speech: false,
        }
    }

    fn process(&mut self, input: &[i16], out: &mut Vec<i16>) {
        for &sample in input {
            let is_silence = sample.unsigned_abs() <= self.silence_threshold as u16;
            if is_silence {
                let limit = if self.has_speech {
                    self.max_internal_silence_samples
                } else {
                    self.leading_pad_samples
                };
                if self.pending_silence.len() < limit {
                    self.pending_silence.push(sample);
                }
                continue;
            }

            out.extend_from_slice(&self.pending_silence);
            self.pending_silence.clear();
            self.has_speech = true;
            out.push(sample);
        }
    }

    fn finish(&mut self, out: &mut Vec<i16>) {
        if self.has_speech {
            let keep = self.pending_silence.len().min(self.trailing_pad_samples);
            out.extend_from_slice(&self.pending_silence[..keep]);
            if keep < self.trailing_pad_samples {
                out.resize(out.len() + (self.trailing_pad_samples - keep), 0);
            }
        }
        self.pending_silence.clear();
        self.has_speech = false;
    }
}

struct PcmEmitter<'a> {
    session: &'a SynthesisSession,
    trimmer: Option<PcmSilenceTrimmer>,
    first_pcm_logged: bool,
    start: Instant,
    request_id: &'a str,
    source: &'static str,
}

impl<'a> PcmEmitter<'a> {
    fn new(
        session: &'a SynthesisSession,
        request_id: &'a str,
        start: Instant,
        source: &'static str,
        sentence_pause_ms: u32,
    ) -> Self {
        let trimmer = if sentence_pause_ms == 0 {
            None
        } else {
            Some(PcmSilenceTrimmer::new(
                OUTPUT_SAMPLE_RATE_HZ,
                sentence_pause_ms,
            ))
        };
        Self {
            session,
            trimmer,
            first_pcm_logged: false,
            start,
            request_id,
            source,
        }
    }

    fn push(&mut self, samples: &[i16]) {
        if let Some(trimmer) = self.trimmer.as_mut() {
            let mut trimmed = Vec::with_capacity(samples.len());
            trimmer.process(samples, &mut trimmed);
            self.emit(&trimmed);
        } else {
            self.emit(samples);
        }
    }

    fn finish(&mut self) {
        if let Some(trimmer) = self.trimmer.as_mut() {
            let mut trimmed = Vec::with_capacity(trimmer.trailing_pad_samples);
            trimmer.finish(&mut trimmed);
            self.emit(&trimmed);
        }
    }

    fn emit(&mut self, samples: &[i16]) {
        if samples.is_empty() {
            return;
        }
        if !self.first_pcm_logged {
            self.first_pcm_logged = true;
            log_latency(&format!(
                "request={} first {} PCM frame in {}ms samples={}",
                self.request_id,
                self.source,
                self.start.elapsed().as_millis(),
                samples.len()
            ));
        }
        let mut pcm_bytes = Vec::with_capacity(samples.len() * 2);
        for &sample in samples {
            pcm_bytes.extend_from_slice(&sample.to_le_bytes());
        }
        self.session.push_pcm(&pcm_bytes);
    }
}

fn for_each_webm_frame(
    spec: &MatroskaSpec,
    mut on_frame: impl FnMut(&[u8]) -> Result<(), String>,
) -> Result<(), String> {
    match spec {
        MatroskaSpec::SimpleBlock(_) => {
            let sb: SimpleBlock = spec.try_into().map_err(|e| format!("SimpleBlock parse error: {e:?}"))?;
            let frames = sb.read_frame_data().map_err(|e| format!("read_frame_data error: {e:?}"))?;
            for frame in frames {
                on_frame(frame.data)?;
            }
        }
        MatroskaSpec::Block(_) => {
            let b: Block = spec.try_into().map_err(|e| format!("Block parse error: {e:?}"))?;
            let frames = b.read_frame_data().map_err(|e| format!("read_frame_data error: {e:?}"))?;
            for frame in frames {
                on_frame(frame.data)?;
            }
        }
        _ => {}
    }
    Ok(())
}

fn spawn_synthesis_worker(
    request_id: String,
    session: Arc<SynthesisSession>,
    text: String,
    voice: String,
    rate: String,
    volume: String,
    pitch: String,
    beatrice_config: Option<BeatriceConfig>,
    sentence_pause_ms: u32,
) {
    thread::spawn(move || {
        let request_start = Instant::now();
        log_latency(&format!(
            "request={request_id} native worker started textChars={}",
            text.chars().count()
        ));
        let audio_buffer = Arc::new(AudioBuffer::new());
        let decoder_session = Arc::clone(&session);
        let decoder_buffer = Arc::clone(&audio_buffer);
        let decoder_stop = Arc::clone(&session.stopped);
        let decoder_request_id = request_id.clone();
        let decoder_start = request_start;
        let beatrice_config_clone = beatrice_config.clone();

        let decoder_handle = thread::spawn(move || {
            let codec = match decoder_buffer.peek_format(&decoder_stop) {
                Ok(c) => c,
                Err(error) => {
                    decoder_session.fail(error);
                    return;
                }
            };

            let reader = BlockingAudioReader {
                buffer: decoder_buffer,
                stopped: Arc::clone(&decoder_stop),
            };

            if let Some(config) = beatrice_config_clone.filter(|c| c.enabled) {
                let beatrice_load_start = Instant::now();
                let mut beatrice_inst = match beatrice::new(
                    &config.model_path,
                    24000.0,
                    OUTPUT_SAMPLE_RATE_HZ as f64,
                    1,
                    1,
                ) {
                    Ok(b) => b,
                    Err(error) => {
                        decoder_session.fail(format!("Beatrice model load failed: {error}"));
                        return;
                    }
                };
                log_latency(&format!(
                    "request={decoder_request_id} Beatrice model loaded in {}ms",
                    beatrice_load_start.elapsed().as_millis()
                ));

                if let Err(error) = beatrice_inst.set_target_speaker(config.speaker_id) {
                    decoder_session.fail(format!("Beatrice set target speaker failed: {error}"));
                    return;
                }
                beatrice_inst.set_pitch_shift(config.pitch_shift);
                beatrice_inst.set_formant_shift(config.formant_shift);
                beatrice_inst.set_average_source_pitch(config.average_source_pitch);
                beatrice_inst.set_intonation_intensity(config.intonation_intensity);
                beatrice_inst.set_pitch_correction(config.pitch_correction);
                beatrice_inst.set_pitch_correction_type(config.pitch_correction_type);
                beatrice_inst.set_min_source_pitch(config.min_source_pitch);
                beatrice_inst.set_max_source_pitch(config.max_source_pitch);
                beatrice_inst.set_vq_num_neighbors(config.vq_num_neighbors);

                let mut sample_buffer = VecDeque::new();
                const HOP_SIZE: usize = 240; // 240 samples @ 24kHz = 10ms
                let mut pcm_emitter = PcmEmitter::new(
                    &decoder_session,
                    &decoder_request_id,
                    decoder_start,
                    "Beatrice",
                    sentence_pause_ms,
                );

                let mut process_samples = |samples: &[f32]| -> Result<(), String> {
                    for &sample in samples {
                        sample_buffer.push_back(sample);
                    }
                    while sample_buffer.len() >= HOP_SIZE {
                        let mut hop = [0.0f32; HOP_SIZE];
                        for item in hop.iter_mut() {
                            *item = sample_buffer.pop_front().unwrap();
                        }
                        match beatrice_inst.infer(&hop) {
                            Ok(out_samples) => {
                                let pcm_samples: Vec<i16> =
                                    out_samples.into_iter().map(float_to_pcm16_soft).collect();
                                pcm_emitter.push(&pcm_samples);
                            }
                            Err(error) => {
                                return Err(format!("Beatrice inference error: {error}"));
                            }
                        }
                    }
                    Ok(())
                };

                match codec {
                    AudioCodec::WebmOpus => {
                        let mut opus_dec = match OpusDecoder::new(24000, Channels::Mono) {
                            Ok(dec) => dec,
                            Err(error) => {
                                decoder_session.fail(format!("Opus decoder init error: {error}"));
                                return;
                            }
                        };
                        let mut float_buf = vec![0.0f32; 5760];
                        let iter = WebmIterator::new(reader, &[]);
                        for tag in iter {
                            if decoder_stop.load(Ordering::SeqCst) {
                                break;
                            }
                            match tag {
                                Ok(ref spec) => {
                                    let res = for_each_webm_frame(spec, |frame_data| {
                                        match opus_dec.decode_float(frame_data, &mut float_buf, false) {
                                            Ok(samples_decoded) => {
                                                process_samples(&float_buf[..samples_decoded])
                                            }
                                            Err(err) => Err(format!("Opus decode error: {err}")),
                                        }
                                    });
                                    if let Err(err) = res {
                                        decoder_session.fail(err);
                                        return;
                                    }
                                }
                                Err(e) => {
                                    if !decoder_stop.load(Ordering::SeqCst) {
                                        decoder_session.fail(format!("WebM parse error: {e:?}"));
                                    }
                                    break;
                                }
                            }
                        }
                    }
                    AudioCodec::Mp3 => {
                        let mut mp3_decoder = Mp3Decoder::new(reader);
                        loop {
                            if decoder_stop.load(Ordering::SeqCst) {
                                break;
                            }
                            match mp3_decoder.next_frame() {
                                Ok(frame) => {
                                    let float_samples: Vec<f32> = if frame.channels == 2 {
                                        frame.data.chunks_exact(2)
                                            .map(|pair| ((pair[0] as f32 + pair[1] as f32) * 0.5) / 32768.0)
                                            .collect()
                                    } else {
                                        frame.data.into_iter()
                                            .map(|s| (s as f32) / 32768.0)
                                            .collect()
                                    };
                                    if let Err(err) = process_samples(&float_samples) {
                                        decoder_session.fail(err);
                                        return;
                                    }
                                }
                                Err(Mp3Error::Eof) => break,
                                Err(error) => {
                                    decoder_session.fail(format!("mp3 decode error: {error}"));
                                    return;
                                }
                            }
                        }
                    }
                }

                drop(process_samples);

                if !sample_buffer.is_empty() && !decoder_stop.load(Ordering::SeqCst) {
                    let mut hop = [0.0f32; HOP_SIZE];
                    let mut idx = 0;
                    while let Some(s) = sample_buffer.pop_front() {
                        if idx < HOP_SIZE {
                            hop[idx] = s;
                            idx += 1;
                        }
                    }
                    if let Ok(out_samples) = beatrice_inst.infer(&hop) {
                        let pcm_samples: Vec<i16> =
                            out_samples.into_iter().map(float_to_pcm16_soft).collect();
                        pcm_emitter.push(&pcm_samples);
                    }
                }
                if !decoder_stop.load(Ordering::SeqCst) {
                    pcm_emitter.finish();
                }
                decoder_session.finish();
            } else {
                match codec {
                    AudioCodec::WebmOpus => {
                        let mut opus_dec = match OpusDecoder::new(
                            OUTPUT_SAMPLE_RATE_HZ,
                            Channels::Mono,
                        ) {
                            Ok(dec) => dec,
                            Err(error) => {
                                decoder_session.fail(format!("Opus decoder init error: {error}"));
                                return;
                            }
                        };
                        let mut i16_buf = vec![0i16; 5760 * 2];
                        let mut pcm_emitter = PcmEmitter::new(
                            &decoder_session,
                            &decoder_request_id,
                            decoder_start,
                            "Opus",
                            sentence_pause_ms,
                        );
                        let iter = WebmIterator::new(reader, &[]);
                        for tag in iter {
                            if decoder_stop.load(Ordering::SeqCst) {
                                break;
                            }
                            match tag {
                                Ok(ref spec) => {
                                    let res = for_each_webm_frame(spec, |frame_data| {
                                        match opus_dec.decode(frame_data, &mut i16_buf, false) {
                                            Ok(samples_decoded) => {
                                                pcm_emitter.push(&i16_buf[..samples_decoded]);
                                                Ok(())
                                            }
                                            Err(err) => Err(format!("Opus decode error: {err}")),
                                        }
                                    });
                                    if let Err(err) = res {
                                        decoder_session.fail(err);
                                        return;
                                    }
                                }
                                Err(e) => {
                                    if !decoder_stop.load(Ordering::SeqCst) {
                                        decoder_session.fail(format!("WebM parse error: {e:?}"));
                                    }
                                    break;
                                }
                            }
                        }
                        if !decoder_stop.load(Ordering::SeqCst) {
                            pcm_emitter.finish();
                        }
                        decoder_session.finish();
                    }
                    AudioCodec::Mp3 => {
                        let mut mp3_decoder = Mp3Decoder::new(reader);
                        let mut last_sample: i16 = 0;
                        let mut pcm_emitter = PcmEmitter::new(
                            &decoder_session,
                            &decoder_request_id,
                            decoder_start,
                            "MP3",
                            sentence_pause_ms,
                        );
                        loop {
                            if decoder_stop.load(Ordering::SeqCst) {
                                decoder_session.finish();
                                break;
                            }
                            match mp3_decoder.next_frame() {
                                Ok(frame) => {
                                    let mono_samples: Vec<i16> = if frame.channels == 2 {
                                        frame.data.chunks_exact(2)
                                            .map(|pair| ((pair[0] as i32 + pair[1] as i32) / 2) as i16)
                                            .collect()
                                    } else {
                                        frame.data
                                    };

                                    let mut pcm_samples =
                                        Vec::with_capacity(mono_samples.len() * 2);
                                    if frame.sample_rate == 24000 {
                                        // Linear interpolation 24kHz -> 48kHz
                                        for &s in &mono_samples {
                                            let mid = ((last_sample as i32 + s as i32) / 2) as i16;
                                            pcm_samples.push(mid);
                                            pcm_samples.push(s);
                                            last_sample = s;
                                        }
                                    } else {
                                        pcm_samples.extend_from_slice(&mono_samples);
                                    }

                                    pcm_emitter.push(&pcm_samples);
                                }
                                Err(Mp3Error::Eof) => {
                                    pcm_emitter.finish();
                                    decoder_session.finish();
                                    break;
                                }
                                Err(error) => {
                                    decoder_session.fail(format!("mp3 decode error: {error}"));
                                    break;
                                }
                            }
                        }
                    }
                }
            }
        });

        let network_session = Arc::clone(&session);
        let network_buffer = Arc::clone(&audio_buffer);
        let network_request_id = request_id.clone();
        let network_result = TOKIO_RUNTIME.block_on(async move {
            let client = shared_client()?;
            let mut stream = client
                .stream(
                    text,
                    SpeakOptions {
                        voice,
                        rate,
                        volume,
                        pitch,
                        ..SpeakOptions::default()
                    },
                )
                .await
                .map_err(|error| error.to_string())?;
            let mut first_audio_logged = false;

            while let Some(event) = stream.next().await {
                if network_session.stopped.load(Ordering::SeqCst) {
                    break;
                }
                match event.map_err(|error| error.to_string())? {
                    SynthesisEvent::Audio(chunk) => {
                        if !first_audio_logged {
                            first_audio_logged = true;
                            log_latency(&format!(
                                "request={network_request_id} first audio chunk in {}ms bytes={}",
                                request_start.elapsed().as_millis(),
                                chunk.len()
                            ));
                        }
                        network_buffer.push(&chunk)
                    }
                    SynthesisEvent::Boundary(_) => {}
                }
            }

            Ok::<(), String>(())
        });

        if let Err(error) = network_result {
            audio_buffer.fail(error.clone());
            session.fail(error);
        } else {
            audio_buffer.close();
        }

        let _ = decoder_handle.join();
        if session.last_error().is_none() {
            session.finish();
        }
        log_latency(&format!(
            "request={request_id} native worker finished in {}ms",
            request_start.elapsed().as_millis()
        ));
    });
}

fn log_latency(message: &str) {
    #[cfg(not(debug_assertions))]
    let _ = message;

    #[cfg(debug_assertions)]
    #[cfg(target_os = "android")]
    unsafe {
        unsafe extern "C" {
            fn __android_log_write(prio: i32, tag: *const i8, text: *const i8) -> i32;
        }

        let tag = CString::new("EdgeTtsLatency").expect("valid log tag");
        if let Ok(text) = CString::new(message) {
            let _ = __android_log_write(
                ANDROID_LOG_INFO,
                tag.as_ptr().cast(),
                text.as_ptr().cast(),
            );
        }
    }

    #[cfg(debug_assertions)]
    #[cfg(not(target_os = "android"))]
    eprintln!("{message}");
}

fn log_error(message: &str) {
    #[cfg(target_os = "android")]
    unsafe {
        unsafe extern "C" {
            fn __android_log_write(prio: i32, tag: *const i8, text: *const i8) -> i32;
        }

        let tag = CString::new("EdgeTtsNative").expect("valid log tag");
        if let Ok(text) = CString::new(message) {
            let _ = __android_log_write(
                ANDROID_LOG_ERROR,
                tag.as_ptr().cast(),
                text.as_ptr().cast(),
            );
        }
    }

    #[cfg(not(target_os = "android"))]
    eprintln!("[ERROR] {message}");
}

fn read_java_string(env: &mut JNIEnv<'_>, value: JString<'_>) -> Result<String, String> {
    env.get_string(&value)
        .map(|java_str| java_str.into())
        .map_err(|error| error.to_string())
}

fn into_java_string(env: &mut JNIEnv<'_>, value: Option<String>) -> jstring {
    match value {
        Some(value) => env
            .new_string(value)
            .map(|string| string.into_raw())
            .unwrap_or(null_mut()),
        None => null_mut(),
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_top_initsnow_edge_1tts_1android_EdgeTtsNative_nativeListVoices(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jstring {
    let result = TOKIO_RUNTIME.block_on(async move {
        let voices = shared_client()?
            .list_voices()
            .await
            .map_err(|error| error.to_string())?;
        serde_json::to_string(&voices).map_err(|error| error.to_string())
    });

    into_java_string(
        &mut env,
        Some(result.unwrap_or_else(|error| format!("ERROR: {error}"))),
    )
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_top_initsnow_edge_1tts_1android_EdgeTtsNative_nativeBeginSynthesis(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    request_id: JString<'_>,
    text: JString<'_>,
    voice: JString<'_>,
    rate: JString<'_>,
    volume: JString<'_>,
    pitch: JString<'_>,
    sentence_pause_ms: jint,
) -> jstring {
    let result = (|| -> Result<(), String> {
        let request_id = read_java_string(&mut env, request_id)?;
        let text = read_java_string(&mut env, text)?;
        let voice = read_java_string(&mut env, voice)?;
        let rate = read_java_string(&mut env, rate)?;
        let volume = read_java_string(&mut env, volume)?;
        let pitch = read_java_string(&mut env, pitch)?;

        let sentence_pause_ms = normalize_sentence_pause_ms(sentence_pause_ms);
        let session = Arc::new(SynthesisSession::new());
        insert_session(request_id.clone(), Arc::clone(&session))?;
        spawn_synthesis_worker(
            request_id,
            session,
            text,
            voice,
            rate,
            volume,
            pitch,
            None,
            sentence_pause_ms,
        );
        Ok(())
    })();

    if let Err(ref err) = result {
        log_error(&format!("nativeBeginSynthesis failed: {err}"));
    }

    into_java_string(&mut env, result.err())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_top_initsnow_edge_1tts_1android_EdgeTtsNative_nativeBeginSynthesisWithBeatrice(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    request_id: JString<'_>,
    text: JString<'_>,
    voice: JString<'_>,
    rate: JString<'_>,
    volume: JString<'_>,
    pitch: JString<'_>,
    beatrice_config_json: JString<'_>,
    sentence_pause_ms: jint,
) -> jstring {
    let result = (|| -> Result<(), String> {
        let request_id = read_java_string(&mut env, request_id)?;
        let text = read_java_string(&mut env, text)?;
        let voice = read_java_string(&mut env, voice)?;
        let rate = read_java_string(&mut env, rate)?;
        let volume = read_java_string(&mut env, volume)?;
        let pitch = read_java_string(&mut env, pitch)?;
        let beatrice_config = if !beatrice_config_json.is_null() {
            match read_java_string(&mut env, beatrice_config_json) {
                Ok(json) if !json.trim().is_empty() => {
                    serde_json::from_str::<BeatriceConfig>(&json)
                        .map_err(|e| format!("Invalid beatrice config json: {e}"))?
                        .into()
                }
                _ => None,
            }
        } else {
            None
        };

        let sentence_pause_ms = normalize_sentence_pause_ms(sentence_pause_ms);
        let session = Arc::new(SynthesisSession::new());
        insert_session(request_id.clone(), Arc::clone(&session))?;
        spawn_synthesis_worker(
            request_id,
            session,
            text,
            voice,
            rate,
            volume,
            pitch,
            beatrice_config,
            sentence_pause_ms,
        );
        Ok(())
    })();

    if let Err(ref err) = result {
        log_error(&format!("nativeBeginSynthesisWithBeatrice failed: {err}"));
    }

    into_java_string(&mut env, result.err())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_top_initsnow_edge_1tts_1android_EdgeTtsNative_nativeGetBeatriceModelInfo(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    model_path: JString<'_>,
) -> jstring {
    let model_path = match read_java_string(&mut env, model_path) {
        Ok(v) => v,
        Err(err) => return into_java_string(&mut env, Some(format!("ERROR: {err}"))),
    };
    let path = std::path::Path::new(&model_path);
    if !path.is_dir() {
        return into_java_string(&mut env, Some("ERROR: Model path is not a directory".to_string()));
    }
    let mut toml_path = None;
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file() && p.extension().map(|e| e == "toml").unwrap_or(false) {
                toml_path = Some(p);
                break;
            }
        }
    }
    let Some(toml_path) = toml_path else {
        return into_java_string(&mut env, Some("ERROR: No .toml file found in directory".to_string()));
    };

    match beatrice::BeatriceToml::load_from_tomlpath(&toml_path) {
        Ok(toml) => {
            #[derive(serde::Serialize)]
            struct VoiceItem {
                id: u32,
                name: String,
                description: String,
                average_pitch: f64,
            }
            #[derive(serde::Serialize)]
            struct ModelResponse {
                name: String,
                version: String,
                description: String,
                voices: Vec<VoiceItem>,
            }
            let voices: Vec<VoiceItem> = toml
                .get_voices_sorted()
                .into_iter()
                .map(|(id, v)| VoiceItem {
                    id,
                    name: v.name.clone(),
                    description: v.description.clone(),
                    average_pitch: v.average_pitch,
                })
                .collect();
            let response = ModelResponse {
                name: toml.model.name,
                version: toml.model.version,
                description: toml.model.description,
                voices,
            };
            let json = serde_json::to_string(&response).unwrap_or_else(|e| format!("ERROR: {e}"));
            into_java_string(&mut env, Some(json))
        }
        Err(err) => into_java_string(&mut env, Some(format!("ERROR: {err}"))),
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_top_initsnow_edge_1tts_1android_EdgeTtsNative_nativeIsBeatriceSupported(
    _env: JNIEnv<'_>,
    _class: JClass<'_>,
) -> jni::sys::jboolean {
    #[cfg(any(target_arch = "aarch64", target_arch = "x86_64", target_os = "windows"))]
    {
        1
    }
    #[cfg(not(any(target_arch = "aarch64", target_arch = "x86_64", target_os = "windows")))]
    {
        0
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_top_initsnow_edge_1tts_1android_EdgeTtsNative_nativeReadPcmChunk(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    request_id: JString<'_>,
    max_bytes: i32,
) -> jbyteArray {
    let request_id = match read_java_string(&mut env, request_id) {
        Ok(value) => value,
        Err(_) => return null_mut(),
    };
    let max_bytes = max_bytes.max(1024) as usize;
    let Some(session) = session(&request_id) else {
        return null_mut();
    };
    let Some(bytes) = session.read_pcm(max_bytes) else {
        return null_mut();
    };
    env.byte_array_from_slice(&bytes)
        .map(JByteArray::into_raw)
        .unwrap_or(null_mut())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_top_initsnow_edge_1tts_1android_EdgeTtsNative_nativeGetLastError(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    request_id: JString<'_>,
) -> jstring {
    let request_id = match read_java_string(&mut env, request_id) {
        Ok(value) => value,
        Err(error) => return into_java_string(&mut env, Some(error)),
    };
    let error = session(&request_id).and_then(|session| session.last_error());
    into_java_string(&mut env, error)
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_top_initsnow_edge_1tts_1android_EdgeTtsNative_nativeStop(
    mut env: JNIEnv<'_>,
    _class: JClass<'_>,
    request_id: JString<'_>,
) {
    if let Ok(request_id) = read_java_string(&mut env, request_id) {
        if let Some(session) = remove_session(&request_id) {
            session.stop();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sentence_pause_normalization_keeps_disabled_mode() {
        assert_eq!(normalize_sentence_pause_ms(0), 0);
        assert_eq!(normalize_sentence_pause_ms(-1), 0);
        assert_eq!(normalize_sentence_pause_ms(10), MIN_SENTENCE_PAUSE_MS);
        assert_eq!(normalize_sentence_pause_ms(10_000), MAX_SENTENCE_PAUSE_MS);
    }

    #[test]
    fn pcm_emitter_passes_through_when_pause_adjustment_disabled() {
        let session = SynthesisSession::new();
        let input: Vec<i16> = vec![0i16; 960]
            .into_iter()
            .chain(vec![2_000i16; 480])
            .chain(vec![0i16; 960])
            .collect();
        let mut emitter = PcmEmitter::new(&session, "test-req", Instant::now(), "test", 0);
        emitter.push(&input);
        emitter.finish();

        let output = session.read_pcm(usize::MAX).expect("pcm chunk");
        let mut expected = Vec::with_capacity(input.len() * 2);
        for sample in input {
            expected.extend_from_slice(&sample.to_le_bytes());
        }
        assert_eq!(output, expected);
    }

    #[test]
    fn test_beatrice_config_deserialize() {
        let json = r#"{
            "enabled": true,
            "model_path": "some/path",
            "speaker_id": 1,
            "pitch_shift": 2.5,
            "formant_shift": -0.5
        }"#;
        let config: BeatriceConfig = serde_json::from_str(json).expect("valid config");
        assert!(config.enabled);
        assert_eq!(config.model_path, "some/path");
        assert_eq!(config.speaker_id, 1);
        assert!((config.pitch_shift - 2.5).abs() < 1e-4);
        assert!((config.formant_shift - -0.5).abs() < 1e-4);
        assert!((config.average_source_pitch - 52.0).abs() < 1e-4);
    }

    #[test]
    fn test_beatrice_toml_deserialize() {
        let toml_str = r#"
            [model]
            version = "2.0.0-rc.0"
            name = "TestModel"
            description = "A test model"

            [voice.0]
            name = "Speaker 0"
            description = "Main speaker"
            average_pitch = 60.0
        "#;
        let toml: beatrice::BeatriceToml = toml::from_str(toml_str).expect("valid toml");
        assert_eq!(toml.model.name, "TestModel");
        assert_eq!(toml.model.version, "2.0.0-rc.0");
        assert_eq!(toml.voice["0"].name, "Speaker 0");
        let sorted = toml.get_voices_sorted();
        assert_eq!(sorted.len(), 1);
        assert_eq!(sorted[0].0, 0);
        assert_eq!(sorted[0].1.name, "Speaker 0");
    }

    #[test]
    fn test_beatrice_resampler() {
        let mut resampler = beatrice::BeatriceResampler::new(24000.0, 48000.0, 1, 1);
        let input = vec![0.0f32; 240];
        for i in 0..5 {
            let beatrice_in = resampler.convert_to_beatrice_input(&input);
            assert!(!beatrice_in.is_empty());
            if i > 0 {
                assert_eq!(beatrice_in.len(), 160);
            }
        }
        let processed = vec![0.0f32; 240];
        let out = resampler.convert_from_beatrice_output(&processed);
        assert!(!out.is_empty());
    }

    #[test]
    fn test_synthesis_session_pcm() {
        let request_id = "test-req-1".to_string();
        let session = Arc::new(SynthesisSession::new());
        insert_session(request_id.clone(), Arc::clone(&session)).expect("insert");

        spawn_synthesis_worker(
            request_id.clone(),
            Arc::clone(&session),
            "Hello test".to_string(),
            "zh-CN-XiaoyiNeural".to_string(),
            "+0%".to_string(),
            "+0%".to_string(),
            "+0Hz".to_string(),
            None,
            200,
        );

        let mut total_bytes = 0;
        while let Some(chunk) = session.read_pcm(4096) {
            total_bytes += chunk.len();
        }
        remove_session(&request_id);

        assert!(total_bytes > 0, "Expected PCM bytes to be synthesized and decoded");
        assert!(session.last_error().is_none(), "Expected no error, got: {:?}", session.last_error());
    }

    #[test]
    fn silence_trimmer_uses_configured_sentence_pause() {
        let sample_rate = OUTPUT_SAMPLE_RATE_HZ;
        let sentence_pause_ms = 300;
        let lead_samples = samples_for_ms(sample_rate, LEADING_SILENCE_MS);
        let pause_samples = samples_for_ms(sample_rate, sentence_pause_ms);
        let speech_len = samples_for_ms(sample_rate, 100);
        let speech = vec![2_000i16; speech_len];
        // Edge silence is near-zero dither, not always exact zeros.
        let long_silence = vec![1i16; samples_for_ms(sample_rate, 1_000)];

        let mut input = Vec::new();
        input.extend_from_slice(&long_silence);
        input.extend_from_slice(&speech);
        input.extend_from_slice(&long_silence);
        input.extend_from_slice(&speech);
        input.extend_from_slice(&long_silence);

        let mut trimmer = PcmSilenceTrimmer::new(sample_rate, sentence_pause_ms);
        let mut output = Vec::new();
        for chunk in input.chunks(960) {
            trimmer.process(chunk, &mut output);
        }
        trimmer.finish(&mut output);

        assert_eq!(
            output.len(),
            lead_samples + speech_len + pause_samples + speech_len + pause_samples
        );
        assert!(output[..lead_samples].iter().all(|&s| s == 1));
        assert!(
            output[lead_samples..lead_samples + speech_len]
                .iter()
                .all(|&s| s == 2_000)
        );
        assert!(
            output[lead_samples + speech_len..lead_samples + speech_len + pause_samples]
                .iter()
                .all(|&s| s == 1)
        );
        assert!(
            output[output.len() - pause_samples..]
                .iter()
                .all(|&s| s == 1)
        );
    }

    #[test]
    fn silence_trimmer_preserves_short_internal_pauses() {
        let sample_rate = OUTPUT_SAMPLE_RATE_HZ;
        let sentence_pause_ms = 200;
        let speech = vec![2_000i16; samples_for_ms(sample_rate, 100)];
        let short_pause = vec![0i16; samples_for_ms(sample_rate, 100)];
        let mut input = vec![0i16; samples_for_ms(sample_rate, 500)];
        input.extend_from_slice(&speech);
        input.extend_from_slice(&short_pause);
        input.extend_from_slice(&speech);
        input.extend_from_slice(&vec![0i16; samples_for_ms(sample_rate, 500)]);

        let mut trimmer = PcmSilenceTrimmer::new(sample_rate, sentence_pause_ms);
        let mut output = Vec::new();
        trimmer.process(&input, &mut output);
        trimmer.finish(&mut output);

        assert_eq!(
            output.len(),
            samples_for_ms(sample_rate, LEADING_SILENCE_MS)
                + speech.len()
                + short_pause.len()
                + speech.len()
                + samples_for_ms(sample_rate, sentence_pause_ms)
        );
    }

    #[test]
    fn silence_trimmer_drops_silence_only_audio() {
        let mut trimmer = PcmSilenceTrimmer::new(OUTPUT_SAMPLE_RATE_HZ, 200);
        let mut output = Vec::new();
        trimmer.process(&vec![1i16; OUTPUT_SAMPLE_RATE_HZ as usize], &mut output);
        trimmer.finish(&mut output);
        assert!(output.is_empty());
    }

    #[test]
    fn silence_trimmer_pads_short_trailing_silence() {
        let sample_rate = OUTPUT_SAMPLE_RATE_HZ;
        let sentence_pause_ms = 400;
        let speech = vec![2_000i16; samples_for_ms(sample_rate, 100)];
        let short_tail = vec![0i16; samples_for_ms(sample_rate, 100)];
        let mut input = Vec::new();
        input.extend_from_slice(&speech);
        input.extend_from_slice(&short_tail);

        let mut trimmer = PcmSilenceTrimmer::new(sample_rate, sentence_pause_ms);
        let mut output = Vec::new();
        trimmer.process(&input, &mut output);
        trimmer.finish(&mut output);

        assert_eq!(
            output.len(),
            speech.len() + samples_for_ms(sample_rate, sentence_pause_ms)
        );
        assert!(output[speech.len()..].iter().all(|&s| s == 0));
    }

    #[test]
    fn silence_trimmer_clamps_sentence_pause() {
        let sample_rate = OUTPUT_SAMPLE_RATE_HZ;
        let low = PcmSilenceTrimmer::new(sample_rate, 0);
        assert_eq!(
            low.trailing_pad_samples,
            samples_for_ms(sample_rate, MIN_SENTENCE_PAUSE_MS)
        );
        let high = PcmSilenceTrimmer::new(sample_rate, 10_000);
        assert_eq!(
            high.trailing_pad_samples,
            samples_for_ms(sample_rate, MAX_SENTENCE_PAUSE_MS)
        );
    }
}

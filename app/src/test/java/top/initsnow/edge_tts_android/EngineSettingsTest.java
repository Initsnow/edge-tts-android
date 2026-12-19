package top.initsnow.edge_tts_android;

import static org.junit.Assert.assertEquals;

import org.junit.Test;

public final class EngineSettingsTest {
    @Test
    public void normalizesSentencePauseRangeAndStep() {
        assertEquals(50, EngineSettings.normalizeSentencePauseMs(0));
        assertEquals(200, EngineSettings.normalizeSentencePauseMs(200));
        assertEquals(75, EngineSettings.normalizeSentencePauseMs(70));
        assertEquals(600, EngineSettings.normalizeSentencePauseMs(1000));
    }
}

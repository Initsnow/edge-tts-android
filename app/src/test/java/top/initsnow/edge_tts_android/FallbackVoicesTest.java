package top.initsnow.edge_tts_android;

import static org.junit.Assert.assertEquals;
import static org.junit.Assert.assertNotNull;

import org.junit.Test;

public final class FallbackVoicesTest {
    @Test
    public void includesMissingItalianVoices() {
        VoiceInfo giuseppe = find("it-IT-GiuseppeMultilingualNeural");
        VoiceInfo elsa = find("it-IT-ElsaNeural");

        assertNotNull(giuseppe);
        assertNotNull(elsa);
        assertEquals("it-IT", giuseppe.getLocaleTag());
        assertEquals("ita", giuseppe.toLocale().getISO3Language());
    }

    private static VoiceInfo find(String shortName) {
        for (VoiceInfo voice : FallbackVoices.all()) {
            if (shortName.equals(voice.getShortName())) {
                return voice;
            }
        }
        return null;
    }
}

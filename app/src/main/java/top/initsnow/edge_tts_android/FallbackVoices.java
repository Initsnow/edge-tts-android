package top.initsnow.edge_tts_android;

import java.util.ArrayList;
import java.util.Collections;
import java.util.List;

/**
 * Edge Read Aloud voices that still synthesize correctly but are intermittently
 * omitted from Microsoft's public voices/list response.
 *
 * <p>The live list is preferred when a voice is present there; these entries are
 * only used to fill gaps so high-quality voices such as Giuseppe Multilingual
 * and Elsa remain selectable.</p>
 */
final class FallbackVoices {
    private static final List<VoiceInfo> VOICES = Collections.unmodifiableList(createVoices());

    private FallbackVoices() {
    }

    static List<VoiceInfo> all() {
        return VOICES;
    }

    private static List<VoiceInfo> createVoices() {
        List<VoiceInfo> voices = new ArrayList<>(20);
        add(voices, "de-DE-AmalaNeural", "Female",
                "Microsoft Amala Online (Natural) - German (Germany)");
        add(voices, "de-DE-ConradNeural", "Male",
                "Microsoft Conrad Online (Natural) - German (Germany)");
        add(voices, "de-DE-FlorianMultilingualNeural", "Male",
                "Microsoft FlorianMultilingual Online (Natural) - German (Germany)");
        add(voices, "de-DE-KatjaNeural", "Female",
                "Microsoft Katja Online (Natural) - German (Germany)");
        add(voices, "de-DE-KillianNeural", "Male",
                "Microsoft Killian Online (Natural) - German (Germany)");
        add(voices, "de-DE-SeraphinaMultilingualNeural", "Female",
                "Microsoft SeraphinaMultilingual Online (Natural) - German (Germany)");
        add(voices, "en-AU-WilliamNeural", "Male",
                "Microsoft William Online (Natural) - English (Australia)");
        add(voices, "en-GB-LibbyNeural", "Female",
                "Microsoft Libby Online (Natural) - English (United Kingdom)");
        add(voices, "en-GB-MaisieNeural", "Female",
                "Microsoft Maisie Online (Natural) - English (United Kingdom)");
        add(voices, "en-GB-RyanNeural", "Male",
                "Microsoft Ryan Online (Natural) - English (United Kingdom)");
        add(voices, "en-GB-SoniaNeural", "Female",
                "Microsoft Sonia Online (Natural) - English (United Kingdom)");
        add(voices, "en-GB-ThomasNeural", "Male",
                "Microsoft Thomas Online (Natural) - English (United Kingdom)");
        add(voices, "fr-FR-DeniseNeural", "Female",
                "Microsoft Denise Online (Natural) - French (France)");
        add(voices, "fr-FR-EloiseNeural", "Female",
                "Microsoft Eloise Online (Natural) - French (France)");
        add(voices, "fr-FR-HenriNeural", "Male",
                "Microsoft Henri Online (Natural) - French (France)");
        add(voices, "fr-FR-RemyMultilingualNeural", "Male",
                "Microsoft RemyMultilingual Online (Natural) - French (France)");
        add(voices, "fr-FR-VivienneMultilingualNeural", "Female",
                "Microsoft VivienneMultilingual Online (Natural) - French (France)");
        add(voices, "it-IT-ElsaNeural", "Female",
                "Microsoft Elsa Online (Natural) - Italian (Italy)");
        add(voices, "it-IT-GiuseppeMultilingualNeural", "Male",
                "Microsoft GiuseppeMultilingual Online (Natural) - Italian (Italy)");
        add(voices, "pt-BR-ThalitaMultilingualNeural", "Female",
                "Microsoft ThalitaMultilingual Online (Natural) - Portuguese (Brazil)");
        return voices;
    }

    private static void add(
            List<VoiceInfo> voices,
            String shortName,
            String gender,
            String friendlyName
    ) {
        String locale = localeFromShortName(shortName);
        String voiceName = shortName.substring(locale.length() + 1);
        String fullName = "Microsoft Server Speech Text to Speech Voice ("
                + locale + ", " + voiceName + ")";
        voices.add(new VoiceInfo(fullName, shortName, locale, gender, friendlyName));
    }

    private static String localeFromShortName(String shortName) {
        String[] parts = shortName.split("-", 3);
        if (parts.length < 2) {
            return "";
        }
        return parts[0] + "-" + parts[1];
    }
}

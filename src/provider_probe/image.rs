use codepursuit_core::{
    CasBlobReferenceV1, CasSensitivity, ContextAttachmentReader, ContextCompiler, InputAttachment,
    InputAttachmentPath, ProviderRequest, SemanticLedgerEntry, Sha256Digest, TurnInputSource,
};
use codepursuit_protocol::{ContextEpoch, ModelAttemptId, TurnId};
use sha2::{Digest, Sha256};
use std::sync::Arc;

const PROMPT: &str = "Name the colors of the vertical stripes in the attached image from left to right. Include repeats. Reply only with the English color names separated by spaces, without punctuation.";

// Only this in-memory PNG is available to the probe's context compiler.
#[derive(Debug)]
struct ProbePng(Vec<u8>);

impl ContextAttachmentReader for ProbePng {
    fn read(&self, _: &CasBlobReferenceV1) -> Result<Vec<u8>, String> {
        Ok(self.0.clone())
    }
}

fn stripes() -> Vec<u8> {
    let row: Vec<u8> = [
        [0, 0, 255],
        [255, 255, 0],
        [255, 0, 0],
        [0, 255, 0],
        [0, 0, 255],
    ]
    .into_iter()
    .flat_map(|color| color.repeat(64))
    .collect();
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, 320, 128);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().expect("valid probe PNG header");
    writer
        .write_image_data(&row.repeat(128))
        .expect("fixed RGB stripes fill the probe PNG");
    writer.finish().expect("in-memory PNG can be finalized");
    bytes
}

pub(super) fn request() -> ProviderRequest {
    let bytes = stripes();
    let blob = CasBlobReferenceV1::new(
        Sha256Digest::from_bytes(Sha256::digest(&bytes).into()),
        bytes.len() as u64,
        "image/png",
        CasSensitivity::Public,
    )
    .expect("fixed probe PNG fits a blob");
    let image = InputAttachment::new(
        InputAttachmentPath::new("probe.png").expect("valid probe image name"),
        blob,
    )
    .expect("fixed probe PNG fits an input attachment");
    let input = SemanticLedgerEntry::UserInputAccepted {
        turn_id: TurnId::new("provider-probe-image-turn").expect("valid probe turn ID"),
        source: TurnInputSource::User,
        input: PROMPT.to_owned(),
        attachments: vec![image],
    };
    ProviderRequest::Start {
        attempt_id: ModelAttemptId::new("provider-probe-image-attempt")
            .expect("valid probe attempt ID"),
        context: ContextCompiler::default()
            .with_attachment_reader(Arc::new(ProbePng(bytes)))
            .compile(ContextEpoch(1), &[input])
            .expect("fixed probe image and prompt fit the canonical context"),
    }
}

pub(super) fn matches(text: &str) -> bool {
    let mut words = text.split_whitespace();
    ["blue", "yellow", "red", "green", "blue"]
        .into_iter()
        .all(|color| {
            words
                .next()
                .is_some_and(|word| word.eq_ignore_ascii_case(color))
        })
        && words.next().is_none()
}

#[cfg(test)]
mod tests {
    use super::{PROMPT, matches, request};
    use base64::Engine as _;
    use codepursuit_core::{
        AccountProfileIdentity, ProviderApiSurfaceV1, ProviderEndpointV1, ProviderKind,
        ProviderModelIdentity, ProviderTargetV1, ProviderTransportOptionsFingerprint,
    };
    use codepursuit_providers::{NativeProviderAdapter, OpenAiResponsesAdapter};

    #[test]
    fn image_probe_sends_the_stripes_as_a_png_without_naming_the_colors() {
        let target = ProviderTargetV1::new(
            ProviderKind::new("openai").unwrap(),
            ProviderEndpointV1::new("http://127.0.0.1", "/v1", "probe").unwrap(),
            AccountProfileIdentity::profile("probe").unwrap(),
            ProviderApiSurfaceV1::new("responses", "fixture").unwrap(),
            ProviderModelIdentity::new("fixture").unwrap(),
            ProviderTransportOptionsFingerprint::new("probe").unwrap(),
        );
        let adapter: &dyn NativeProviderAdapter = &OpenAiResponsesAdapter::new(target).unwrap();
        let encoded = adapter.encode_request(&request(), None).unwrap();
        let body: serde_json::Value = serde_json::from_slice(encoded.test_body()).unwrap();
        let message = &body["input"][0];
        assert_eq!(message["role"], "user");
        let parts = message["content"].as_array().unwrap();
        assert_eq!(parts.len(), 3);
        assert_eq!(parts[0]["text"], PROMPT);
        assert_eq!(parts[1]["text"], "[Attached image: probe.png]");
        for color in ["blue", "yellow", "red", "green"] {
            assert!(!PROMPT.to_ascii_lowercase().contains(color));
        }
        assert_eq!(parts[2]["type"], "input_image");
        let url = parts[2]["image_url"].as_str().unwrap();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(url.strip_prefix("data:image/png;base64,").unwrap())
            .unwrap();
        let mut reader = png::Decoder::new(std::io::Cursor::new(bytes))
            .read_info()
            .unwrap();
        let mut pixels = vec![0; reader.output_buffer_size().unwrap()];
        let frame = reader.next_frame(&mut pixels).unwrap();
        reader.finish().unwrap();
        assert_eq!((frame.width, frame.height), (320, 128));
        assert_eq!(frame.color_type, png::ColorType::Rgb);
        assert_eq!(frame.bit_depth, png::BitDepth::Eight);
        let blue = [0, 0, 255];
        let yellow = [255, 255, 0];
        let red = [255, 0, 0];
        let green = [0, 255, 0];
        let expected = [blue, yellow, red, green, blue];
        for (i, pixel) in pixels.chunks_exact(3).enumerate() {
            assert_eq!(pixel, expected[i % 320 / 64]);
        }
    }

    #[test]
    fn image_probe_requires_the_complete_ordered_answer() {
        assert!(matches("BLUE YELLOW RED GREEN BLUE"));
        assert!(matches("  Blue yellow\nred green blue\n"));
        for text in [
            "",
            "Ready.",
            PROMPT,
            "I can see the image.",
            "blue yellow red green",
            "blue red yellow green blue",
            "blue yellow red green blue or red",
            "blue yellow red green blue.",
        ] {
            assert!(!matches(text), "{text:?}");
        }
    }
}

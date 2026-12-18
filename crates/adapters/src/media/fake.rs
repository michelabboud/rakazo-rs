//! The deterministic fake service (PAG-15 D1): no network, no
//! billing; one PNG and one small MP4 (the same bytes TS ships).

use async_trait::async_trait;
use base64::{Engine, engine::general_purpose::STANDARD};

use super::{Capabilities, ListedPrices, MediaError, MediaProvider, MediaSignal, Output, Prices, SourceImage, VideoJob, validate_prompt};

const FAKE_PNG_B64: &str =
    "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mP8/x8AAwMCAO+a0u8AAAAASUVORK5CYII=";
const FAKE_VIDEO_B64: &str =
    "AAAAHGZ0eXBtcDQyAAAAAWlzb21tcDQxbXA0MgAAAAFtZGF0AAAAAAAAAKIAAAA1BgUtR1ZK3FxMQz+U78URPNFDqAEAAAMAAQMAAAMAAQIAAeYACwAAAwAAAwAAMlAMA5ErAYAAAAAtJbggH4AuS/yC5A/IAIn5BgO9t9HEF+r47rNYV7n6S4z1713MJAAEnADzGxZAAAAAJCHhBF/ElOkkYeVuuUADwhsHEBtHaIP9400ywAAAegAD8EGJgAAAAshtb292AAAAbG12aGQAAAAA5vhKM+b4SjMAAAJYAAAEsAABAAABAAAAAAAAAAAAAAAAAQAAAAAAAAAAAAAAAAAAAAEAAAAAAAAAAAAAAAAAAEAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAACAAACVHRyYWsAAABcdGtoZAAAAAHm+Eoz5vhKMwAAAAEAAAAAAAAEsAAAAAAAAAAAAAAAAAAAAAAAAQAAAAAAAAAAAAAAAAAAAAEAAAAAAAAAAAAAAAAAAEAAAAAAIAAAACAAAAAAACRlZHRzAAAAHGVsc3QAAAAAAAAAAQAABLAAAAAAAAEAAAAAAcxtZGlhAAAAIG1kaGQAAAAA5vhKM+b4SjMAAAJYAAAEsFXEAAAAAAAxaGRscgAAAAAAAAAAdmlkZQAAAAAAAAAAAAAAAENvcmUgTWVkaWEgVmlkZW8AAAABc21pbmYAAAAUdm1oZAAAAAEAAAAAAAAAAAAAACRkaW5mAAAAHGRyZWYAAAAAAAAAAQAAAAx1cmwgAAAAAQAAATNzdGJsAAAAoXN0c2QAAAAAAAAAAQAAAJFhdmMxAAAAAAAAAAEAAAAAAAAAAAAAAAAAAAAAACAAIABIAAAASAAAAAAAAAABAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAGP//AAAAJ2F2Y0MBZAAL/+EADCdkAAusVlDDeBRghQEABCjuPLD9+PgAAAAACmZpZWwBAAAAAApjaHJtAAAAAAAYc3R0cwAAAAAAAAABAAAAAgAAAlgAAAAUc3RzcwAAAAAAAAABAAAAAQAAAA5zZHRwAAAAACAQAAAAHHN0c2MAAAAAAAAAAQAAAAEAAAABAAAAAQAAABxzdHN6AAAAAAAAAAAAAAACAAAAagAAACgAAAAYc3RjbwAAAAAAAAACAAAALAAAAJY=";

/// The fake service, offered only when configured (E1).
pub struct FakeMediaProvider;

#[async_trait]
impl MediaProvider for FakeMediaProvider {
    fn id(&self) -> &'static str {
        "fake"
    }

    fn capabilities(&self) -> Capabilities {
        Capabilities {
            images: true,
            video: true,
            offline: true,
            image_edits: true,
        }
    }

    fn prices(&self) -> Prices {
        Prices {
            image_micros: 0,
            video_micros: 0,
        }
    }

    fn prices_listed(&self) -> Option<ListedPrices> {
        None
    }

    async fn image(
        &self,
        _prompt: &str,
        _images: &[SourceImage],
        signal: &MediaSignal,
    ) -> Result<Output, MediaError> {
        signal.check()?;
        Ok(Output {
            bytes: STANDARD.decode(FAKE_PNG_B64).expect("fake png literal"),
            mime: "image/png",
            cost_micros: Some(0),
        })
    }

    async fn start_video(
        &self,
        _prompt: &str,
        signal: &MediaSignal,
    ) -> Result<VideoJob, MediaError> {
        signal.check()?;
        Ok(VideoJob::Queued {
            id: "fake-video".to_owned(),
            progress: Some(0.0),
        })
    }

    async fn poll_video(
        &self,
        id: &str,
        signal: &MediaSignal,
    ) -> Result<VideoJob, MediaError> {
        signal.check()?;
        Ok(VideoJob::Completed {
            id: id.to_owned(),
            output: Output {
                bytes: STANDARD.decode(FAKE_VIDEO_B64).expect("fake video literal"),
                mime: "video/mp4",
                cost_micros: Some(0),
            },
        })
    }
}

/// The fake prompt rule still applies (TS validates the prompt
/// schema in the shared helpers; the fake's own methods do not
/// — kept here for callers that probe with `validate_prompt`).
pub fn validate_fake_prompt(prompt: &str) -> Result<String, MediaError> {
    validate_prompt(prompt)
}

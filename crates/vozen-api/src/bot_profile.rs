use std::{sync::Arc, time::Duration};

use axum::http::{HeaderValue, StatusCode};
use serde::Deserialize;
use serde_json::{Map, Value, json};

const DISCORD_API: &str = "https://discord.com/api/v10";
const PROFILE_POLICY: &str = include_str!("bot-profile-policy.json");
pub(super) const MAX_PROFILE_BODY: usize = 5_600_256;
const MAX_IMAGE_BYTES: usize = 2 * 1024 * 1024;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ProfileEdit {
    nick: Option<String>,
    avatar: Option<String>,
    banner: Option<String>,
    #[serde(default)]
    reset: bool,
}

#[derive(Clone)]
pub struct DiscordBotProfile {
    client: reqwest::Client,
    auth: HeaderValue,
    bot_id: Arc<dyn Fn() -> Option<String> + Send + Sync>,
    pub(super) uploads: Arc<tokio::sync::Semaphore>,
}

impl DiscordBotProfile {
    pub fn new(
        token: &str,
        bot_id: impl Fn() -> Option<String> + Send + Sync + 'static,
    ) -> Option<Self> {
        if token.is_empty() {
            return None;
        }
        let mut auth = HeaderValue::from_str(&format!("Bot {token}")).ok()?;
        auth.set_sensitive(true);
        Some(Self {
            client: reqwest::Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(Duration::from_secs(10))
                .build()
                .ok()?,
            auth,
            bot_id: Arc::new(bot_id),
            uploads: Arc::new(tokio::sync::Semaphore::new(2)),
        })
    }

    pub(super) async fn read(&self, guild: &str) -> Result<Value, ProfileError> {
        let bot = (self.bot_id)().ok_or(ProfileError::Unavailable)?;
        let member = self
            .client
            .get(format!("{DISCORD_API}/guilds/{guild}/members/{bot}"))
            .header("Authorization", self.auth.clone())
            .send()
            .await
            .map_err(|_| ProfileError::Unavailable)?;
        let member = read_member(member).await?;
        let user = &member["user"];
        let mut profile = profile_fields(&member);
        profile["botId"] = json!(bot);
        profile["defaultName"] = json!(user["username"].as_str().unwrap_or("Vozen TTS"));
        profile["defaultAvatar"] = user["avatar"].clone();
        Ok(profile)
    }

    pub(super) async fn update(
        &self,
        guild: &str,
        edit: ProfileEdit,
    ) -> Result<Value, ProfileError> {
        let patch = tokio::task::spawn_blocking(move || edit.into_patch())
            .await
            .map_err(|_| ProfileError::Unavailable)??;
        let member = self
            .client
            .patch(format!("{DISCORD_API}/guilds/{guild}/members/@me"))
            .header("Authorization", self.auth.clone())
            .json(&patch)
            .send()
            .await
            .map_err(|_| ProfileError::Unavailable)?;
        Ok(profile_fields(&read_member(member).await?))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ProfileError {
    InvalidName,
    InvalidImage,
    InvalidEdit,
    MissingPermission,
    Busy,
    Unavailable,
}

impl ProfileError {
    pub(super) fn response(self) -> (StatusCode, &'static str) {
        match self {
            Self::InvalidName => (StatusCode::BAD_REQUEST, "invalid_name"),
            Self::InvalidImage => (StatusCode::BAD_REQUEST, "invalid_image"),
            Self::InvalidEdit => (StatusCode::BAD_REQUEST, "invalid_profile"),
            Self::MissingPermission => (StatusCode::FORBIDDEN, "discord_permission"),
            Self::Busy => (StatusCode::TOO_MANY_REQUESTS, "rate_limited"),
            Self::Unavailable => (StatusCode::BAD_GATEWAY, "discord_unavailable"),
        }
    }
}

async fn read_member(response: reqwest::Response) -> Result<Value, ProfileError> {
    match response.status() {
        StatusCode::OK => response.json().await.map_err(|_| ProfileError::Unavailable),
        StatusCode::FORBIDDEN => Err(ProfileError::MissingPermission),
        StatusCode::TOO_MANY_REQUESTS => Err(ProfileError::Busy),
        _ => Err(ProfileError::Unavailable),
    }
}

fn profile_fields(member: &Value) -> Value {
    json!({
        "nick": member["nick"],
        "bio": member["bio"],
        "avatar": member["avatar"],
        "banner": member["banner"],
    })
}

impl ProfileEdit {
    /// True only for a new avatar or banner. A reset removes them, which a server may always do,
    /// also after its Premium ended.
    pub(super) fn changes_images(&self) -> bool {
        self.avatar.is_some() || self.banner.is_some()
    }

    fn into_patch(self) -> Result<Value, ProfileError> {
        let mut patch = Map::new();
        if self.reset {
            if self.nick.is_some() || self.avatar.is_some() || self.banner.is_some() {
                return Err(ProfileError::InvalidEdit);
            }
            return Ok(json!({"nick": null, "avatar": null, "banner": null}));
        }
        if let Some(nick) = self.nick {
            validate_name(&nick)?;
            patch.insert(
                "nick".into(),
                if nick.is_empty() {
                    Value::Null
                } else {
                    json!(nick)
                },
            );
        }
        for (key, image, max_side) in [("avatar", self.avatar, 1024), ("banner", self.banner, 2048)]
        {
            if let Some(image) = image {
                patch.insert(
                    key.into(),
                    json!(profile_image(&image, max_side).map_err(|_| ProfileError::InvalidImage)?),
                );
            }
        }
        if patch.is_empty() {
            return Err(ProfileError::InvalidEdit);
        }
        Ok(Value::Object(patch))
    }
}

fn validate_name(name: &str) -> Result<(), ProfileError> {
    if name.chars().count() > 32
        || (!name.is_empty() && name.trim().is_empty())
        || name.chars().any(char::is_control)
    {
        return Err(ProfileError::InvalidName);
    }
    let policy: Value = serde_json::from_str(PROFILE_POLICY).expect("bundled profile policy");
    let compact = normalized_profile_text(name);
    let blocked = policy["blocked_terms"]
        .as_array()
        .unwrap()
        .iter()
        .any(|term| compact.contains(term.as_str().unwrap()))
        || policy["blocked_words"]
            .as_array()
            .unwrap()
            .iter()
            .any(|term| {
                let term = term.as_str().unwrap();
                compact == term
                    || name
                        .split(|c: char| !c.is_alphanumeric())
                        .any(|word| normalized_profile_text(word) == term)
            });
    if blocked {
        Err(ProfileError::InvalidName)
    } else {
        Ok(())
    }
}

fn normalized_profile_text(value: &str) -> String {
    value
        .chars()
        .flat_map(char::to_lowercase)
        .filter_map(|c| {
            let c = match c {
                '\u{ff01}'..='\u{ff5e}' => char::from_u32(c as u32 - 0xfee0).unwrap(),
                other => other,
            };
            Some(match c {
                '0' | 'ο' | 'о' | 'ò' | 'ó' | 'ô' | 'õ' | 'ö' => 'o',
                '1' | '!' | 'і' | 'í' | 'ì' | 'î' | 'ï' => 'i',
                '3' | 'е' | 'é' | 'è' | 'ê' | 'ë' => 'e',
                '4' | '@' | 'а' | 'à' | 'á' | 'â' | 'ã' | 'ä' => 'a',
                '5' | '$' => 's',
                '7' | 'τ' | 'т' => 't',
                'ç' | 'с' => 'c',
                'ù' | 'ú' | 'û' | 'ü' => 'u',
                'ñ' => 'n',
                'ɡ' => 'g',
                c if c.is_ascii_alphanumeric() => c,
                _ => return None,
            })
        })
        .collect()
}

fn animated_image(bytes: &[u8]) -> bool {
    let png = bytes.starts_with(b"\x89PNG\r\n\x1a\n");
    let webp = bytes.len() >= 12 && &bytes[..4] == b"RIFF" && &bytes[8..12] == b"WEBP";
    if !png && !webp {
        return false;
    }
    let mut offset = if png { 8 } else { 12 };
    while offset + 12 <= bytes.len() {
        let (kind, length) = if png {
            (
                &bytes[offset + 4..offset + 8],
                u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize,
            )
        } else {
            (
                &bytes[offset..offset + 4],
                u32::from_le_bytes(bytes[offset + 4..offset + 8].try_into().unwrap()) as usize,
            )
        };
        if png && kind == b"acTL" || webp && (kind == b"ANIM" || kind == b"ANMF") {
            return true;
        }
        let overhead = if png { 12 } else { 8 + (length % 2) };
        let Some(next) = offset
            .checked_add(length)
            .and_then(|n| n.checked_add(overhead))
        else {
            return false;
        };
        offset = next;
    }
    false
}

fn profile_image(data: &str, max_side: u32) -> Result<String, Box<dyn std::error::Error>> {
    use base64::{Engine, engine::general_purpose::STANDARD};
    if data.len() > 2_800_000 {
        return Err("Image exceeds 2 MB.".into());
    }
    let (prefix, encoded) = data
        .split_once(",")
        .filter(|(p, _)| {
            matches!(
                *p,
                "data:image/png;base64" | "data:image/jpeg;base64" | "data:image/webp;base64"
            )
        })
        .ok_or("Upload a PNG, JPEG or WebP image.")?;
    let bytes = STANDARD.decode(encoded)?;
    if bytes.len() > MAX_IMAGE_BYTES || animated_image(&bytes) {
        return Err("Choose a static image up to 2 MB.".into());
    }
    let format = match prefix {
        "data:image/png;base64" => image::ImageFormat::Png,
        "data:image/jpeg;base64" => image::ImageFormat::Jpeg,
        _ => image::ImageFormat::WebP,
    };
    let mut reader = image::ImageReader::with_format(std::io::Cursor::new(bytes), format);
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(4096);
    limits.max_image_height = Some(4096);
    limits.max_alloc = Some(64 * 1024 * 1024);
    reader.limits(limits);
    let (kind, bytes) = fitted_image(reader.decode()?, max_side, MAX_IMAGE_BYTES)?;
    Ok(format!(
        "data:image/{kind};base64,{}",
        STANDARD.encode(bytes)
    ))
}

/// Discord shows avatars and banners well below 4096 px, so a large photo is made smaller here
/// instead of being refused because its lossless PNG is over the limit.
fn fitted_image(
    mut picture: image::DynamicImage,
    max_side: u32,
    max_bytes: usize,
) -> image::ImageResult<(&'static str, Vec<u8>)> {
    let mut side = picture.width().max(picture.height()).min(max_side);
    loop {
        if picture.width().max(picture.height()) > side {
            picture = picture.resize(side, side, image::imageops::FilterType::Lanczos3);
        }
        let mut png = std::io::Cursor::new(Vec::new());
        picture.write_to(&mut png, image::ImageFormat::Png)?;
        // The second check ends the loop for any limit: a picture of one pixel cannot shrink.
        if png.get_ref().len() <= max_bytes || side <= 1 {
            return Ok(("png", png.into_inner()));
        }
        // JPEG has no transparency, so only an opaque picture may become one.
        if picture
            .to_rgba8()
            .pixels()
            .all(|pixel| pixel.0[3] == u8::MAX)
        {
            let mut jpeg = Vec::new();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut jpeg, 90)
                .encode_image(&picture.to_rgb8())?;
            if jpeg.len() <= max_bytes {
                return Ok(("jpeg", jpeg));
            }
        }
        side = side * 3 / 4;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{Engine, engine::general_purpose::STANDARD};

    fn patch(json: Value) -> Result<Value, ProfileError> {
        serde_json::from_value::<ProfileEdit>(json)
            .unwrap()
            .into_patch()
    }

    #[test]
    fn profile_edits_touch_only_requested_fields_and_preserve_bio() {
        assert_eq!(
            patch(json!({"nick":"Vozen QA"})),
            Ok(json!({"nick":"Vozen QA"}))
        );
        assert_eq!(patch(json!({"nick":""})), Ok(json!({"nick":null})));
        assert_eq!(
            patch(json!({"reset":true})),
            Ok(json!({"nick":null,"avatar":null,"banner":null}))
        );
        assert_eq!(
            patch(json!({"reset":true,"nick":"Mixed"})),
            Err(ProfileError::InvalidEdit)
        );
        assert!(serde_json::from_value::<ProfileEdit>(json!({"bio":"edited"})).is_err());
        assert_eq!(
            patch(json!({"nick":"a\nb"})),
            Err(ProfileError::InvalidName)
        );
        assert_eq!(
            patch(json!({"nick":"a".repeat(33)})),
            Err(ProfileError::InvalidName)
        );
    }

    #[test]
    fn only_a_new_image_counts_as_an_image_change() {
        for (edit, expected) in [
            (json!({"reset":true}), false),
            (json!({"nick":"Vozen QA"}), false),
            (json!({"avatar":null,"banner":null}), false),
            (json!({"avatar":"data"}), true),
            (json!({"banner":"data"}), true),
            (json!({"reset":true,"avatar":"data"}), true),
        ] {
            let parsed: ProfileEdit = serde_json::from_value(edit.clone()).unwrap();
            assert_eq!(parsed.changes_images(), expected, "{edit}");
        }
    }

    #[test]
    fn profile_images_are_decoded_and_reencoded_under_limits() {
        let mut png = std::io::Cursor::new(Vec::new());
        image::DynamicImage::new_rgba8(2, 2)
            .write_to(&mut png, image::ImageFormat::Png)
            .unwrap();
        let encoded = STANDARD.encode(png.into_inner());
        let image = format!("data:image/png;base64,{encoded}");
        let valid = patch(json!({"avatar":image})).unwrap();
        assert!(
            valid["avatar"]
                .as_str()
                .unwrap()
                .starts_with("data:image/png;base64,")
        );
        assert_eq!(
            patch(json!({"avatar":format!("data:image/jpeg;base64,{encoded}")})),
            Err(ProfileError::InvalidImage)
        );
        assert_eq!(
            patch(json!({"banner":"data:image/png;base64,broken"})),
            Err(ProfileError::InvalidImage)
        );
        assert_eq!(
            patch(json!({"banner":"a".repeat(2_800_001)})),
            Err(ProfileError::InvalidImage)
        );
    }

    /// Smooth gradients with light sensor-like noise, like a photo: small as a JPEG, several MB
    /// as a lossless PNG.
    fn photo(width: u32, height: u32) -> image::RgbImage {
        image::RgbImage::from_fn(width, height, |x, y| {
            let noise =
                (x.wrapping_mul(7919) ^ y.wrapping_mul(104729)).wrapping_mul(2654435761) >> 28;
            let channel = |value: u32| (value.min(240) + noise) as u8;
            image::Rgb([
                channel(x * 255 / width),
                channel(y * 255 / height),
                channel((x + y) * 255 / (width + height)),
            ])
        })
    }

    #[test]
    fn large_photos_within_the_upload_limit_are_fitted_not_rejected() {
        for (key, width, height, max_side) in
            [("avatar", 2000, 2000, 1024), ("banner", 2400, 900, 2048)]
        {
            let photo = photo(width, height);
            let mut upload = Vec::new();
            image::codecs::jpeg::JpegEncoder::new_with_quality(&mut upload, 70)
                .encode_image(&photo)
                .unwrap();
            assert!(
                upload.len() <= MAX_IMAGE_BYTES,
                "the {key} fixture must be within the upload limit"
            );
            let mut lossless = std::io::Cursor::new(Vec::new());
            photo
                .write_to(&mut lossless, image::ImageFormat::Png)
                .unwrap();
            assert!(
                lossless.get_ref().len() > MAX_IMAGE_BYTES,
                "the {key} fixture must be over the limit as a full-size PNG"
            );

            let input = format!("data:image/jpeg;base64,{}", STANDARD.encode(upload));
            let saved = patch(json!({key: input})).unwrap();
            let encoded = saved[key].as_str().unwrap().split_once(',').unwrap().1;
            let bytes = STANDARD.decode(encoded).unwrap();
            assert!(bytes.len() <= MAX_IMAGE_BYTES, "{key}");
            let fitted = image::load_from_memory(&bytes).unwrap();
            assert_eq!(fitted.width(), max_side, "{key}");
            assert_eq!(fitted.height(), height * max_side / width, "{key}");
        }
    }

    #[test]
    fn images_over_the_limit_become_jpeg_only_when_they_are_opaque() {
        const LIMIT: usize = 4_000;
        let opaque = image::DynamicImage::ImageRgb8(photo(64, 64)).to_rgba8();
        let mut see_through = image::RgbaImage::from_fn(64, 64, |x, y| {
            let noise = x.wrapping_mul(7919) ^ y.wrapping_mul(104729);
            image::Rgba(noise.wrapping_mul(2654435761).to_le_bytes())
        });
        for (x, _, pixel) in see_through.enumerate_pixels_mut() {
            pixel.0[3] = if x < 32 { 0 } else { u8::MAX };
        }

        let (kind, bytes) = fitted_image(opaque.into(), 1024, LIMIT).unwrap();
        assert_eq!(kind, "jpeg");
        assert!(bytes.len() <= LIMIT);
        assert_eq!(image::load_from_memory(&bytes).unwrap().width(), 64);

        let (kind, bytes) = fitted_image(see_through.into(), 1024, LIMIT).unwrap();
        assert_eq!(kind, "png");
        assert!(bytes.len() <= LIMIT);
        let smaller = image::load_from_memory(&bytes).unwrap().to_rgba8();
        assert!(smaller.width() < 64);
        assert_eq!(smaller.get_pixel(0, 0).0[3], 0);
        assert_eq!(
            smaller
                .get_pixel(smaller.width() - 1, smaller.height() - 1)
                .0[3],
            u8::MAX
        );
    }
}

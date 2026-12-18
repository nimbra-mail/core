//! Pictures chosen from the computer for a signature (a logo, mostly), sent inside each
//! message rather than linked from a server.
//!
//! A picture is prepared once, as it is added (`add`): decoded (PNG, JPEG, GIF or WebP),
//! turned upright, made small enough for a signature
//! (`MAX_WIDTH` × `MAX_HEIGHT`, twice the largest size it is shown at, for sharp screens),
//! and written again as PNG (when it has transparency, or when that is lighter) or JPEG,
//! at most `MAX_BYTES`. Writing it again also leaves out everything else the file carried
//! (where and when a photo was taken). It is kept in the app's data folder
//! (`signature-pictures`), named by the SHA-256 of its bytes, and a signature points to it
//! as `nimbra-sig:<that hash>`.
//!
//! Nothing here goes to the network. A message that is sent (or saved as a draft) carries
//! the picture as an inline part (`cid:`, `mail::Outgoing::build`), and the composer and
//! Settings show it from here (`data_uri`).

use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

use crate::rich::{ImageKind, sniff};

/// How a signature's HTML points to a kept picture: `nimbra-sig:` and the hash.
pub const SCHEME: &str = "nimbra-sig:";
/// The largest file that is even read.
pub const MAX_INPUT: usize = 10 * 1024 * 1024;
/// The most a prepared picture may be: it goes out with every message.
pub const MAX_BYTES: usize = 100 * 1024;
/// The prepared picture's largest size, in pixels: twice the largest it is shown at.
pub const MAX_WIDTH: u32 = 600;
pub const MAX_HEIGHT: u32 = 192;
/// Smaller than this on either side is not a picture worth sending.
const MIN_SIDE: u32 = 8;
/// What a decoded picture may take: no file this size is a logo, and these stop one built
/// to take all the memory.
const MAX_DECODED_SIDE: u32 = 12_000;
const MAX_DECODED_BYTES: u64 = 256 * 1024 * 1024;

/// Why a picture could not be added.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PictureError {
    /// Over `MAX_INPUT`.
    TooLarge,
    /// Not a PNG, JPEG, GIF or WebP, or it does not decode.
    NotAPicture,
    /// Too detailed to fit `MAX_BYTES`, even made smaller.
    TooDetailed,
    /// It could not be written to the data folder.
    NotSaved,
}

impl std::fmt::Display for PictureError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::TooLarge => "the picture is larger than 10 MB",
            Self::NotAPicture => "the file is not a PNG, JPEG, GIF or WebP picture",
            Self::TooDetailed => "the picture is too detailed to send in a signature",
            Self::NotSaved => "the picture could not be saved",
        })
    }
}

impl std::error::Error for PictureError {}

/// A picture kept for a signature.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Kept {
    /// The SHA-256 of its bytes, in hex: its name, and what `nimbra-sig:` points to.
    pub id: String,
    /// Its size in pixels.
    pub width: u32,
    pub height: u32,
}

fn dir() -> Option<PathBuf> {
    if let Some(dir) = crate::paths::data_dir() {
        return Some(dir.join("signature-pictures"));
    }
    let home = std::env::var_os("HOME")?;
    Some(Path::new(&home).join("Library/Application Support/Nimbra/signature-pictures"))
}

/// Prepares `bytes` (a file the user chose) and keeps it.
pub fn add(bytes: &[u8]) -> Result<Kept, PictureError> {
    add_in(&dir().ok_or(PictureError::NotSaved)?, bytes)
}

fn add_in(dir: &Path, bytes: &[u8]) -> Result<Kept, PictureError> {
    let (prepared, width, height) = prepare(bytes)?;
    let id = keep_in(dir, &prepared)?;
    Ok(Kept { id, width, height })
}

/// `src` for a kept picture.
pub fn src(id: &str) -> String {
    format!("{SCHEME}{id}")
}

/// The kept picture `src` points to (`nimbra-sig:` and 64 hex digits), if it is one.
pub fn id_of(src: &str) -> Option<&str> {
    let id = src.trim().strip_prefix(SCHEME)?;
    valid_id(id).then_some(id)
}

fn valid_id(id: &str) -> bool {
    id.len() == 64
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn hash(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// The kept picture `id`: its format and bytes, checked again as they are read (its size,
/// its format, and that its bytes are still what its name says).
pub fn load(id: &str) -> Option<(ImageKind, Vec<u8>)> {
    load_in(&dir()?, id)
}

fn load_in(dir: &Path, id: &str) -> Option<(ImageKind, Vec<u8>)> {
    if !valid_id(id) {
        return None;
    }
    let bytes = std::fs::read(dir.join(id)).ok()?;
    if bytes.len() > MAX_BYTES || hash(&bytes) != id {
        return None;
    }
    let kind = sniff(&bytes).filter(|k| matches!(k, ImageKind::Png | ImageKind::Jpeg))?;
    Some((kind, bytes))
}

pub(crate) fn mime(kind: ImageKind) -> &'static str {
    match kind {
        ImageKind::Png => "image/png",
        ImageKind::Jpeg => "image/jpeg",
        ImageKind::Gif => "image/gif",
        ImageKind::Webp => "image/webp",
    }
}

/// The kept picture `src` points to, as a `data:` address (for a web view, or for the
/// message, which makes it an inline part).
pub fn data_uri(src: &str) -> Option<String> {
    data_uri_in(&dir()?, src)
}

fn data_uri_in(dir: &Path, src: &str) -> Option<String> {
    use base64::Engine as _;
    let (kind, bytes) = load_in(dir, id_of(src)?)?;
    Some(format!(
        "data:{};base64,{}",
        mime(kind),
        base64::engine::general_purpose::STANDARD.encode(bytes)
    ))
}

/// `html` with each kept picture (`<img src="nimbra-sig:…" …>`, as `signature::clean`
/// writes it) as a `data:` image, which a message carries as an inline part; one that is
/// no longer kept goes, rather than leaving a broken picture in the message.
pub fn embed(html: &str) -> std::borrow::Cow<'_, str> {
    match dir() {
        Some(dir) => embed_in(&dir, html),
        None => std::borrow::Cow::Borrowed(html),
    }
}

fn embed_in<'a>(dir: &Path, html: &'a str) -> std::borrow::Cow<'a, str> {
    const OPEN: &str = "<img src=\"nimbra-sig:";
    if !html.contains(OPEN) {
        return std::borrow::Cow::Borrowed(html);
    }
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(at) = rest.find(OPEN) {
        out.push_str(&rest[..at]);
        let tag = &rest[at..];
        let Some(end) = tag.find('>').map(|i| i + 1) else {
            break;
        };
        let value_start = "<img src=\"".len();
        let src = tag[value_start..]
            .find('"')
            .map(|len| &tag[value_start..value_start + len]);
        if let Some(data) = src.and_then(|src| data_uri_in(dir, src)) {
            out.push_str("<img src=\"");
            out.push_str(&data);
            out.push_str(&tag[value_start + src.map_or(0, str::len)..end]);
        }
        rest = &tag[end..];
    }
    out.push_str(rest);
    std::borrow::Cow::Owned(out)
}

/// The id of a picture that came back in a message (a draft opened again, whose
/// signature's picture is a `data:` image now): the kept one with the same bytes, or, for
/// one made on another device, the picture kept now, if it is one this app would have
/// made (PNG or JPEG, within the limits). `None` for anything else.
pub fn adopt(bytes: &[u8]) -> Option<String> {
    adopt_in(&dir()?, bytes)
}

fn adopt_in(dir: &Path, bytes: &[u8]) -> Option<String> {
    let id = hash(bytes);
    if load_in(dir, &id).is_some() {
        return Some(id);
    }
    if bytes.len() > MAX_BYTES || !matches!(sniff(bytes), Some(ImageKind::Png | ImageKind::Jpeg)) {
        return None;
    }
    let size = imagesize::blob_size(bytes).ok()?;
    let (width, height) = (
        u32::try_from(size.width).ok()?,
        u32::try_from(size.height).ok()?,
    );
    if !(MIN_SIDE..=MAX_WIDTH).contains(&width) || !(MIN_SIDE..=MAX_HEIGHT).contains(&height) {
        return None;
    }
    // Decoded once, so what is kept is a picture and not just its header.
    image::load_from_memory(bytes).ok()?;
    keep_in(dir, bytes).ok()
}

/// Writes `bytes` under their hash (whole, then renamed into place), unless it is there.
fn keep_in(dir: &Path, bytes: &[u8]) -> Result<String, PictureError> {
    let id = hash(bytes);
    let path = dir.join(&id);
    if load_in(dir, &id).is_some() {
        return Ok(id);
    }
    std::fs::create_dir_all(dir).map_err(|_| PictureError::NotSaved)?;
    let partial = path.with_extension("partial");
    std::fs::write(&partial, bytes).map_err(|_| PictureError::NotSaved)?;
    std::fs::rename(&partial, &path).map_err(|_| PictureError::NotSaved)?;
    Ok(id)
}

/// Deletes the kept pictures no signature uses (`used`: their ids).
pub fn forget_unused(used: &[&str]) {
    if let Some(dir) = dir() {
        forget_unused_in(&dir, used);
    }
}

fn forget_unused_in(dir: &Path, used: &[&str]) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        let ours = valid_id(name) || name.ends_with(".partial");
        if ours && !used.contains(&name) {
            let _ = std::fs::remove_file(entry.path());
        }
    }
}

/// The picture as it is kept: upright, at most `MAX_WIDTH` × `MAX_HEIGHT`, PNG or JPEG, at
/// most `MAX_BYTES`, with nothing but the picture. With its width and height.
pub fn prepare(bytes: &[u8]) -> Result<(Vec<u8>, u32, u32), PictureError> {
    if bytes.len() > MAX_INPUT {
        return Err(PictureError::TooLarge);
    }
    let picture = decode(bytes)?;
    if picture.width() < MIN_SIDE || picture.height() < MIN_SIDE {
        return Err(PictureError::NotAPicture);
    }
    let picture = image::DynamicImage::ImageRgba8(picture.to_rgba8());
    let see_through = picture
        .as_rgba8()
        .is_some_and(|p| p.pixels().any(|px| px.0[3] < 255));
    // Made smaller until it fits: first to the largest size, then by a quarter each time.
    let mut scale = 1f64
        .min(f64::from(MAX_WIDTH) / f64::from(picture.width()))
        .min(f64::from(MAX_HEIGHT) / f64::from(picture.height()));
    loop {
        let width = ((f64::from(picture.width()) * scale).round() as u32).max(1);
        let height = ((f64::from(picture.height()) * scale).round() as u32).max(1);
        if width < MIN_SIDE || height < MIN_SIDE || height < 24 && width < 24 {
            return Err(PictureError::TooDetailed);
        }
        let sized = if (width, height) == (picture.width(), picture.height()) {
            picture.clone()
        } else {
            picture.resize_exact(width, height, image::imageops::FilterType::Lanczos3)
        };
        let png = png(&sized).filter(|b| b.len() <= MAX_BYTES);
        if see_through {
            if let Some(png) = png {
                return Ok((png, width, height));
            }
        } else {
            // Whichever is lighter: PNG for flat colours (a logo), JPEG for a photo.
            for quality in [90, 80, 70] {
                let jpeg = jpeg(&sized, quality).filter(|b| b.len() <= MAX_BYTES);
                let lighter = match (&png, jpeg) {
                    (Some(png), Some(jpeg)) if jpeg.len() < png.len() => Some(jpeg),
                    (Some(png), _) => Some(png.clone()),
                    (None, jpeg) => jpeg,
                };
                if let Some(bytes) = lighter {
                    return Ok((bytes, width, height));
                }
            }
        }
        scale *= 0.75;
    }
}

/// The picture in `bytes`, upright, in the format the bytes say they are in.
fn decode(bytes: &[u8]) -> Result<image::DynamicImage, PictureError> {
    use image::ImageDecoder as _;
    let format = match sniff(bytes) {
        Some(ImageKind::Png) => image::ImageFormat::Png,
        Some(ImageKind::Jpeg) => image::ImageFormat::Jpeg,
        Some(ImageKind::Gif) => image::ImageFormat::Gif,
        Some(ImageKind::Webp) => image::ImageFormat::WebP,
        None => return Err(PictureError::NotAPicture),
    };
    let mut limits = image::Limits::default();
    limits.max_image_width = Some(MAX_DECODED_SIDE);
    limits.max_image_height = Some(MAX_DECODED_SIDE);
    limits.max_alloc = Some(MAX_DECODED_BYTES);
    let mut reader = image::ImageReader::new(std::io::Cursor::new(bytes));
    reader.set_format(format);
    reader.limits(limits);
    let mut decoder = reader
        .into_decoder()
        .map_err(|_| PictureError::NotAPicture)?;
    let orientation = decoder.orientation().ok();
    let mut picture =
        image::DynamicImage::from_decoder(decoder).map_err(|_| PictureError::NotAPicture)?;
    if let Some(orientation) = orientation {
        picture.apply_orientation(orientation);
    }
    Ok(picture)
}

fn png(picture: &image::DynamicImage) -> Option<Vec<u8>> {
    use image::codecs::png::{CompressionType, FilterType, PngEncoder};
    let mut out = Vec::new();
    let encoder =
        PngEncoder::new_with_quality(&mut out, CompressionType::Best, FilterType::Adaptive);
    picture.write_with_encoder(encoder).ok()?;
    Some(out)
}

fn jpeg(picture: &image::DynamicImage, quality: u8) -> Option<Vec<u8>> {
    let mut out = Vec::new();
    let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, quality);
    image::DynamicImage::ImageRgb8(picture.to_rgb8())
        .write_with_encoder(encoder)
        .ok()?;
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp() -> PathBuf {
        static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir =
            std::env::temp_dir().join(format!("nimbra-sig-pictures-{}-{n}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn encoded(picture: image::DynamicImage, format: image::ImageFormat) -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::new());
        picture.write_to(&mut out, format).unwrap();
        out.into_inner()
    }

    /// A logo: flat colours, transparent around it.
    fn logo(width: u32, height: u32) -> Vec<u8> {
        let picture = image::RgbaImage::from_fn(width, height, |x, y| {
            if (x / 40 + y / 40) % 2 == 0 {
                image::Rgba([120, 80, 230, 255])
            } else {
                image::Rgba([0, 0, 0, 0])
            }
        });
        encoded(
            image::DynamicImage::ImageRgba8(picture),
            image::ImageFormat::Png,
        )
    }

    /// A photo: noise, which no format squeezes much.
    fn photo(width: u32, height: u32) -> image::RgbImage {
        let mut seed = 7u32;
        image::RgbImage::from_fn(width, height, |_, _| {
            seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
            let [a, b, c, _] = seed.to_le_bytes();
            image::Rgb([a, b, c])
        })
    }

    #[test]
    fn a_large_logo_is_made_small_and_stays_png() {
        let (bytes, width, height) = prepare(&logo(2400, 1200)).unwrap();
        assert_eq!(sniff(&bytes), Some(ImageKind::Png));
        assert_eq!((width, height), (384, 192));
        assert!(bytes.len() <= MAX_BYTES);
        let size = imagesize::blob_size(&bytes).unwrap();
        assert_eq!((size.width as u32, size.height as u32), (width, height));
    }

    #[test]
    fn a_small_picture_keeps_its_size() {
        let (_, width, height) = prepare(&logo(120, 60)).unwrap();
        assert_eq!((width, height), (120, 60));
    }

    #[test]
    fn a_photo_becomes_a_jpeg_within_the_limit() {
        let jpeg = encoded(
            image::DynamicImage::ImageRgb8(photo(1600, 1600)),
            image::ImageFormat::Jpeg,
        );
        let (bytes, width, height) = prepare(&jpeg).unwrap();
        assert_eq!(sniff(&bytes), Some(ImageKind::Jpeg));
        assert!(bytes.len() <= MAX_BYTES, "{}", bytes.len());
        assert!(width <= MAX_WIDTH && height <= MAX_HEIGHT);
        assert_eq!(width, height);
    }

    #[test]
    fn what_the_file_carried_besides_the_picture_is_left_out() {
        // A PNG with a text chunk ("where it was taken") before its data.
        let mut png = logo(64, 64);
        let chunk = b"tEXtLocation\0Home";
        let mut text = (chunk.len() as u32 - 4).to_be_bytes().to_vec();
        text.extend_from_slice(chunk);
        text.extend_from_slice(&[0, 0, 0, 0]);
        png.splice(33..33, text);
        let (bytes, ..) = prepare(&png).unwrap();
        assert!(!bytes.windows(4).any(|w| w == b"Home"));
    }

    #[test]
    fn webp_and_gif_are_read() {
        let flat = image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            50,
            50,
            image::Rgba([10, 20, 30, 255]),
        ));
        for format in [image::ImageFormat::WebP, image::ImageFormat::Gif] {
            let (_, width, height) = prepare(&encoded(flat.clone(), format)).unwrap();
            assert_eq!((width, height), (50, 50));
        }
    }

    #[test]
    fn what_is_not_a_picture_is_refused() {
        assert_eq!(prepare(b"hello"), Err(PictureError::NotAPicture));
        // SVG is refused like any other format that is not one of the four.
        assert_eq!(
            prepare(
                b"<svg xmlns=\"http://www.w3.org/2000/svg\"><rect width=\"9\" height=\"9\"/></svg>"
            ),
            Err(PictureError::NotAPicture)
        );
        assert_eq!(prepare(&logo(4, 4)), Err(PictureError::NotAPicture));
        let mut big = vec![0u8; MAX_INPUT + 1];
        big[..8].copy_from_slice(b"\x89PNG\r\n\x1a\n");
        assert_eq!(prepare(&big), Err(PictureError::TooLarge));
    }

    #[test]
    fn kept_by_hash_and_read_back_checked() {
        let dir = temp();
        let kept = add_in(&dir, &logo(300, 100)).unwrap();
        assert_eq!(kept.id.len(), 64);
        assert_eq!(add_in(&dir, &logo(300, 100)).unwrap(), kept);
        let src = src(&kept.id);
        assert_eq!(id_of(&src), Some(kept.id.as_str()));
        assert!(
            data_uri_in(&dir, &src)
                .unwrap()
                .starts_with("data:image/png;base64,")
        );
        // A file changed on disk no longer matches its name, and is not used.
        std::fs::write(dir.join(&kept.id), logo(10, 10)).unwrap();
        assert!(load_in(&dir, &kept.id).is_none());
        // Names that are not a hash never reach the file system.
        assert_eq!(id_of("nimbra-sig:../../etc/passwd"), None);
        assert_eq!(id_of(&format!("nimbra-sig:{}", "A".repeat(64))), None);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn a_picture_from_a_draft_is_found_or_adopted() {
        let dir = temp();
        let kept = add_in(&dir, &logo(300, 100)).unwrap();
        let (_, bytes) = load_in(&dir, &kept.id).unwrap();
        assert_eq!(adopt_in(&dir, &bytes), Some(kept.id.clone()));
        // Made on another device: kept here now.
        let (other, ..) = prepare(&logo(90, 30)).unwrap();
        let id = adopt_in(&dir, &other).unwrap();
        assert!(load_in(&dir, &id).is_some());
        // Too large to be one of ours: refused.
        let big = encoded(
            image::DynamicImage::ImageRgb8(photo(900, 300)),
            image::ImageFormat::Png,
        );
        assert_eq!(adopt_in(&dir, &big), None);
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn kept_pictures_go_into_the_message_and_missing_ones_go() {
        let dir = temp();
        let kept = add_in(&dir, &logo(100, 50)).unwrap();
        let missing = "f".repeat(64);
        let html = format!(
            "<p>Ana</p><img src=\"nimbra-sig:{}\" alt=\"Logo\" width=\"64\"><img src=\"nimbra-sig:{missing}\" alt=\"Gone\"><img src=\"https://e.com/a.png\">",
            kept.id
        );
        let out = embed_in(&dir, &html);
        assert!(out.starts_with("<p>Ana</p><img src=\"data:image/png;base64,"));
        assert!(out.contains("\" alt=\"Logo\" width=\"64\">"));
        assert!(!out.contains("Gone") && !out.contains("nimbra-sig:"));
        assert!(out.ends_with("<img src=\"https://e.com/a.png\">"));
        assert!(matches!(
            embed_in(&dir, "<p>x</p>"),
            std::borrow::Cow::Borrowed(_)
        ));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn unused_pictures_are_forgotten() {
        let dir = temp();
        let a = add_in(&dir, &logo(100, 50)).unwrap();
        let b = add_in(&dir, &logo(50, 100)).unwrap();
        std::fs::write(dir.join("notes.txt"), "mine").unwrap();
        forget_unused_in(&dir, &[a.id.as_str()]);
        assert!(load_in(&dir, &a.id).is_some());
        assert!(load_in(&dir, &b.id).is_none());
        assert!(dir.join("notes.txt").exists());
        std::fs::remove_dir_all(dir).ok();
    }
}

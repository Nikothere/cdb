//! The pixels of a photo: getting one ready to send, and reading one that
//! arrived. How it travels in between is `src/photos.rs`.

use std::io::Cursor;

use anyhow::{Context, Result};
use image::codecs::jpeg::JpegEncoder;
use image::{DynamicImage, ImageDecoder, ImageReader, Limits, RgbImage, RgbaImage, imageops};

use crate::photos::MAX_PHOTO_SIDE;

/// What the file dialog offers.
#[cfg(not(target_os = "android"))]
pub const EXTENSIONS: &[&str] = &["jpg", "jpeg", "png", "webp", "gif", "bmp"];

/// Longest side of a photo that is sent.
const SEND_SIDE: u32 = 1600;
/// What a sent photo should fit in; the quality goes down until it does.
const SEND_BYTES: usize = 900 * 1024;
/// Longest side of the wallpaper as it is kept.
#[cfg(not(target_os = "android"))]
const WALLPAPER_SIDE: u32 = 1920;
/// Largest file read from disk or the clipboard.
const MAX_FILE_BYTES: u64 = 60 * 1024 * 1024;

pub struct Prepared {
    pub bytes: Vec<u8>,
    pub width: u32,
    pub height: u32,
}

fn read(bytes: &[u8], max_side: u32) -> Result<DynamicImage> {
    let mut reader = ImageReader::new(Cursor::new(bytes)).with_guessed_format()?;
    // A few kilobytes can claim to be a picture of any size.
    let mut limits = Limits::default();
    limits.max_image_width = Some(max_side);
    limits.max_image_height = Some(max_side);
    limits.max_alloc = Some(512 * 1024 * 1024);
    reader.limits(limits);
    let mut decoder = reader.into_decoder()?;
    let orientation = decoder.orientation()?;
    let mut image = DynamicImage::from_decoder(decoder)?;
    image.apply_orientation(orientation);
    Ok(image)
}

#[cfg(not(target_os = "android"))]
pub fn read_file(path: &std::path::Path) -> Result<Vec<u8>> {
    if std::fs::metadata(path)?.len() > MAX_FILE_BYTES {
        bail_tr!("the file is larger than {} MB", "файл больше {} МБ", "файл більший за {} МБ", "datoteka je veća od {} MB", MAX_FILE_BYTES / 1024 / 1024);
    }
    Ok(std::fs::read(path)?)
}

/// A picture the user picked, ready to be sent.
pub fn prepare_file(bytes: &[u8]) -> Result<Prepared> {
    prepare(read_picked(bytes)?)
}

fn read_picked(bytes: &[u8]) -> Result<DynamicImage> {
    read(bytes, 20_000).context(tr!(
        "this is not a picture that can be used",
        "не удалось открыть картинку",
        "не вдалося відкрити картинку",
        "ovu sliku nije moguće otvoriti"
    ))
}

/// The same for raw pixels, which is what a clipboard holds.
#[cfg(not(target_os = "android"))]
pub fn prepare_pixels(width: usize, height: usize, rgba: Vec<u8>) -> Result<Prepared> {
    let image = RgbaImage::from_raw(width.try_into()?, height.try_into()?, rgba)
        .context("the clipboard's picture has the wrong size")?;
    prepare(DynamicImage::ImageRgba8(image))
}

/// Shrinks it and writes it out as a JPEG of our own. Nothing of the original
/// file is left, which includes where and with what it was taken.
fn prepare(image: DynamicImage) -> Result<Prepared> {
    let image = if image.width().max(image.height()) > SEND_SIDE {
        image.resize(SEND_SIDE, SEND_SIDE, imageops::FilterType::Lanczos3)
    } else {
        image
    };
    let image = on_white(image);
    let (width, height) = image.dimensions();
    let mut quality = 88;
    loop {
        let mut bytes = Vec::new();
        JpegEncoder::new_with_quality(&mut bytes, quality).encode_image(&image)?;
        if bytes.len() <= SEND_BYTES || quality <= 40 {
            return Ok(Prepared { bytes, width, height });
        }
        quality -= 12;
    }
}

/// JPEG has no transparency, and dropping it would turn what is see-through
/// black.
fn on_white(image: DynamicImage) -> RgbImage {
    if !image.color().has_alpha() {
        return image.into_rgb8();
    }
    let mut flat = RgbaImage::from_pixel(image.width(), image.height(), image::Rgba([255; 4]));
    imageops::overlay(&mut flat, &image.into_rgba8(), 0, 0);
    DynamicImage::ImageRgba8(flat).into_rgb8()
}

pub type Pixels = slint::SharedPixelBuffer<slint::Rgba8Pixel>;

/// A photo that arrived, as pixels. `None` if it is not one after all.
pub fn decode(bytes: &[u8]) -> Option<Pixels> {
    Some(pixels(read(bytes, MAX_PHOTO_SIDE).ok()?))
}

/// The same, no larger than `side` either way.
pub fn thumbnail(bytes: &[u8], side: u32) -> Option<Pixels> {
    let image = read(bytes, MAX_PHOTO_SIDE).ok()?;
    let large = image.width().max(image.height()) > side;
    Some(pixels(if large { image.resize(side, side, imageops::FilterType::Triangle) } else { image }))
}

/// A picture picked as the wallpaper: the file to keep, and its pixels.
#[cfg(not(target_os = "android"))]
pub fn prepare_wallpaper(bytes: &[u8]) -> Result<(Vec<u8>, Pixels)> {
    let mut image = read_picked(bytes)?;
    if image.width().max(image.height()) > WALLPAPER_SIDE {
        image = image.resize(WALLPAPER_SIDE, WALLPAPER_SIDE, imageops::FilterType::Lanczos3);
    }
    let mut kept = Cursor::new(Vec::new());
    if image.color().has_alpha() {
        // What is see-through shows the background colour.
        DynamicImage::ImageRgba8(image.to_rgba8()).write_to(&mut kept, image::ImageFormat::Png)?;
    } else {
        JpegEncoder::new_with_quality(&mut kept, 92).encode_image(&image.to_rgb8())?;
    }
    Ok((kept.into_inner(), pixels(image)))
}

#[cfg(not(target_os = "android"))]
pub fn decode_wallpaper(bytes: &[u8]) -> Option<Pixels> {
    Some(pixels(read(bytes, WALLPAPER_SIDE).ok()?))
}

fn pixels(image: DynamicImage) -> Pixels {
    let image = image.into_rgba8();
    slint::SharedPixelBuffer::clone_from_slice(image.as_raw(), image.width(), image.height())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn png(image: RgbaImage) -> Vec<u8> {
        let mut out = Cursor::new(Vec::new());
        image.write_to(&mut out, image::ImageFormat::Png).expect("encode");
        out.into_inner()
    }

    #[test]
    fn a_large_picture_is_shrunk_and_stays_in_shape() {
        // Noise, which is as hard to compress as a picture gets.
        let noise = RgbaImage::from_fn(3200, 1800, |x, y| {
            let n = x.wrapping_mul(2_654_435_761) ^ y.wrapping_mul(40_503).rotate_left(x % 31);
            image::Rgba([n as u8, (n >> 8) as u8, (n >> 16) as u8, 255])
        });
        let sent = prepare_file(&png(noise)).expect("a picture");
        assert_eq!((sent.width, sent.height), (1600, 900));
        assert!(sent.bytes.len() <= crate::photos::MAX_PHOTO_BYTES, "{}", sent.bytes.len());
        let back = decode(&sent.bytes).expect("reads back");
        assert_eq!((back.width(), back.height()), (1600, 900));
    }

    #[test]
    fn what_is_see_through_turns_white() {
        let sent = prepare_file(&png(RgbaImage::from_pixel(8, 8, image::Rgba([0, 0, 0, 0])))).unwrap();
        let back = decode(&sent.bytes).unwrap();
        assert!(back.as_slice().iter().all(|p| p.r > 250 && p.g > 250 && p.b > 250));
    }

    #[test]
    fn where_it_was_taken_does_not_go_along() {
        // A JPEG with an EXIF block, holding what a phone would put there.
        let mut jpeg = prepare(DynamicImage::new_rgb8(16, 16)).unwrap().bytes;
        let exif = b"Exif\0\0GPS 40.4093N 49.8671E";
        let mut block = vec![0xFF, 0xE1];
        block.extend_from_slice(&((exif.len() + 2) as u16).to_be_bytes());
        block.extend_from_slice(exif);
        jpeg.splice(2..2, block);
        let has = |bytes: &[u8]| bytes.windows(4).any(|w| w == b"GPS " || w == b"Exif");
        assert!(has(&jpeg));
        assert!(!has(&prepare_file(&jpeg).unwrap().bytes));
    }

    #[test]
    fn a_wallpaper_is_shrunk_and_reads_back() {
        for alpha in [255, 120] {
            let (kept, shown) = prepare_wallpaper(&png(RgbaImage::from_pixel(3840, 2160, image::Rgba([40, 90, 200, alpha])))).unwrap();
            let back = decode_wallpaper(&kept).expect("reads back");
            assert_eq!((back.width(), back.height()), (1920, 1080));
            assert_eq!((shown.width(), shown.height()), (1920, 1080));
            assert_eq!(back.as_slice()[0].a, alpha);
        }
        assert!(prepare_wallpaper(b"#!/bin/sh").is_err());
    }

    #[test]
    fn a_file_that_is_no_picture_is_refused() {
        assert!(prepare_file(b"#!/bin/sh").is_err());
        assert!(decode(&[0xFF, 0xD8, 0xFF, 0xE0, 1, 2, 3]).is_none());
    }
}

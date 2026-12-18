#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Text,
    Image,
    Link,
    Color,
    Files,
}

#[derive(Clone, Debug)]
pub struct Entry {
    pub kind: Kind,
    pub main: Vec<u8>,
    pub thumb: Vec<u8>,
    pub color: Option<[u8; 3]>,
}

pub fn excluded(private: bool, ignore: bool, history: Option<Option<u32>>) -> bool {
    private || ignore || matches!(history, Some(None | Some(0)))
}

fn color(s: &str) -> Option<[u8; 3]> {
    if let Some(hex) = s
        .strip_prefix('#')
        .filter(|h| h.bytes().all(|b| b.is_ascii_hexdigit()))
    {
        return match hex.len() {
            3 => Some([
                u8::from_str_radix(&hex[0..1], 16).ok()? * 17,
                u8::from_str_radix(&hex[1..2], 16).ok()? * 17,
                u8::from_str_radix(&hex[2..3], 16).ok()? * 17,
            ]),
            6 => Some([
                u8::from_str_radix(&hex[..2], 16).ok()?,
                u8::from_str_radix(&hex[2..4], 16).ok()?,
                u8::from_str_radix(&hex[4..], 16).ok()?,
            ]),
            _ => None,
        };
    }
    let mut components = s.strip_prefix("rgb(")?.strip_suffix(')')?.split(',');
    let mut byte = || {
        let n = components.next()?.trim();
        n.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| n.parse::<u8>().ok())
            .flatten()
    };
    let rgb = [byte()?, byte()?, byte()?];
    components.next().is_none().then_some(rgb)
}

pub fn classify(s: String) -> Entry {
    let rgb = color(&s);
    let kind = if rgb.is_some() {
        Kind::Color
    } else if !s.chars().any(char::is_whitespace)
        && s.split_once("://").is_some_and(|(scheme, rest)| {
            (scheme.eq_ignore_ascii_case("http") || scheme.eq_ignore_ascii_case("https"))
                && !rest.is_empty()
                && !rest.starts_with(['/', '?', '#'])
                && !rest.contains('\\')
        })
        && url::Url::parse(&s).is_ok_and(|u| u.has_host())
    {
        Kind::Link
    } else {
        Kind::Text
    };
    Entry {
        kind,
        main: s.into_bytes(),
        thumb: Vec::new(),
        color: rgb,
    }
}

pub fn wide_paths(bytes: &[u8]) -> Option<Vec<String>> {
    let mut paths = Vec::new();
    let mut path = Vec::new();
    for pair in bytes.chunks_exact(2) {
        let unit = u16::from_le_bytes([pair[0], pair[1]]);
        if unit != 0 {
            path.push(unit);
        } else if path.is_empty() {
            return Some(paths);
        } else {
            paths.push(String::from_utf16(&path).ok()?);
            path.clear();
        }
    }
    None
}

pub fn join_paths(paths: Vec<String>) -> Option<String> {
    (!paths.is_empty() && paths.iter().all(|path| !path.contains(['\r', '\n'])))
        .then(|| paths.join("\n"))
}

#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Format {
    Png,
    Dib,
    Text,
}

#[cfg(any(windows, test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriteOrigin {
    Replay,
    NewCopy,
}

#[cfg(any(windows, test))]
pub fn decode_utf16_text(bytes: &[u8]) -> Option<Entry> {
    let units: Vec<u16> = bytes
        .chunks_exact(2)
        .map(|v| u16::from_le_bytes([v[0], v[1]]))
        .take_while(|&unit| unit != 0)
        .collect();
    let text = String::from_utf16(&units).ok()?;
    (!text.is_empty()).then(|| classify(text))
}

#[cfg(any(windows, test))]
pub fn pick_entry<'a>(
    candidates: impl IntoIterator<Item = (Format, &'a [u8])>,
    max: usize,
) -> Option<Entry> {
    // Prefer the first valid image format before falling back to text (e.g. browser image + URL).
    candidates
        .into_iter()
        .find_map(|(format, bytes)| match format {
            Format::Png => pixels::entry(pixels::decode_png(bytes)?),
            Format::Dib => pixels::entry(pixels::decode_dib(bytes)?),
            Format::Text => decode_utf16_text(bytes),
        })
        .filter(|entry| entry.main.len() + entry.thumb.len() <= max)
}

#[cfg(any(windows, test))]
pub fn prepare_write_entry(
    origin: WriteOrigin,
    format: Format,
    bytes: &[u8],
    max: usize,
) -> Option<Entry> {
    match origin {
        WriteOrigin::Replay => None,
        WriteOrigin::NewCopy => pick_entry([(format, bytes)], max),
    }
}

#[cfg(any(windows, test))]
pub mod pixels {
    use super::*;
    use std::io::Cursor;

    pub struct Image {
        pub width: u32,
        pub height: u32,
        pub rgba: Vec<u8>,
    }
    const PIXELS: usize = 16 * 1024 * 1024;

    fn count(w: u32, h: u32) -> Option<usize> {
        let n = (w as usize).checked_mul(h as usize)?;
        (n > 0 && n <= PIXELS).then_some(n)
    }

    pub fn decode_png(bytes: &[u8]) -> Option<Image> {
        let mut decoder = png::Decoder::new(Cursor::new(bytes));
        decoder.set_transformations(png::Transformations::normalize_to_color8());
        let mut reader = decoder.read_info().ok()?;
        let info = reader.info();
        let n = count(info.width, info.height)?;
        if reader.output_buffer_size() > n * 4 {
            return None;
        }
        let mut frame = vec![0; reader.output_buffer_size()];
        let info = reader.next_frame(&mut frame).ok()?;
        let mut rgba = Vec::with_capacity(n * 4);
        for pixel in frame[..info.buffer_size()].chunks_exact(info.color_type.samples()) {
            match info.color_type {
                png::ColorType::Rgba => rgba.extend_from_slice(pixel),
                png::ColorType::Rgb => rgba.extend_from_slice(&[pixel[0], pixel[1], pixel[2], 255]),
                png::ColorType::Grayscale => {
                    rgba.extend_from_slice(&[pixel[0], pixel[0], pixel[0], 255])
                }
                png::ColorType::GrayscaleAlpha => {
                    rgba.extend_from_slice(&[pixel[0], pixel[0], pixel[0], pixel[1]])
                }
                png::ColorType::Indexed => return None,
            }
        }
        Some(Image {
            width: info.width,
            height: info.height,
            rgba,
        })
    }

    struct Dib {
        width: u32,
        height: u32,
        top_down: bool,
        stride: usize,
        offset: usize,
        step: usize,
        masks: [u32; 4],
    }

    fn dib_layout(bytes: &[u8]) -> Option<Dib> {
        let get = |i| Some(u32::from_le_bytes(bytes.get(i..i + 4)?.try_into().ok()?));
        let header = get(0)? as usize;
        let width = get(4)? as i32;
        let height = get(8)? as i32;
        let bits = get(12)?;
        let compression = get(16)?;
        let step = (bits >> 16) as usize / 8;
        if !matches!(header, 40 | 52 | 56 | 108 | 124)
            || width <= 0
            || !matches!(bits, 0x180001 | 0x200001)
            || !matches!(compression, 0 | 3)
            || (compression == 3 && step != 4)
        {
            return None;
        }
        count(width as u32, height.unsigned_abs())?;
        let stride = (width as usize * step).next_multiple_of(4);
        let pixel_bytes = stride.checked_mul(height.unsigned_abs() as usize)?;
        let palette = (get(32)? as usize).checked_mul(4)?;
        let mask_bytes = if compression == 3 && header == 40 {
            12
        } else {
            0
        };
        let mut offset = header.checked_add(mask_bytes)?.checked_add(palette)?;
        // BITMAPV5HEADER may carry an embedded ICC profile (PROFILE_EMBEDDED = 'MBED') after
        // the pixel bits, or occasionally immediately before them.
        if header == 124 && get(56)? == 0x4d42_4544 {
            let profile_data = get(112)? as usize;
            let profile_size = get(116)? as usize;
            if profile_size > 0
                && profile_data == offset
                && offset
                    .checked_add(profile_size)
                    .and_then(|end| end.checked_add(pixel_bytes))
                    .is_some_and(|total| total <= bytes.len())
            {
                offset += profile_size;
            }
        }
        if offset.checked_add(pixel_bytes)? > bytes.len() {
            return None;
        }
        let masks = if compression == 3 {
            [
                get(40)?,
                get(44)?,
                get(48)?,
                if header >= 56 { get(52)? } else { 0 },
            ]
        } else {
            [0xff0000, 0xff00, 0xff, 0]
        };
        let mut used = 0;
        for (i, mask) in masks.into_iter().enumerate() {
            if i == 3 && mask == 0 {
                continue;
            }
            if mask == 0
                || used & mask != 0
                || (mask >> mask.trailing_zeros()).count_ones()
                    != (32 - mask.leading_zeros() - mask.trailing_zeros())
            {
                return None;
            }
            used |= mask;
        }
        Some(Dib {
            width: width as u32,
            height: height.unsigned_abs(),
            top_down: height < 0,
            stride,
            offset,
            step,
            masks,
        })
    }

    pub fn valid_dib(bytes: &[u8]) -> bool {
        dib_layout(bytes).is_some()
    }

    pub fn valid_png(bytes: &[u8]) -> bool {
        if bytes.get(..16) != Some(b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR") {
            return false;
        }
        let Some(size) = bytes.get(16..24) else {
            return false;
        };
        let w = u32::from_be_bytes(size[..4].try_into().unwrap());
        let h = u32::from_be_bytes(size[4..].try_into().unwrap());
        count(w, h).is_some()
    }

    pub fn decode_dib(bytes: &[u8]) -> Option<Image> {
        let d = dib_layout(bytes)?;
        let mut rgba = Vec::with_capacity(d.width as usize * d.height as usize * 4);
        let mut has_alpha = d.masks[3] == 0;
        for y in 0..d.height as usize {
            let row = if d.top_down {
                y
            } else {
                d.height as usize - 1 - y
            };
            let start = d.offset + row * d.stride;
            for pixel in bytes[start..start + d.width as usize * d.step].chunks_exact(d.step) {
                let raw =
                    u32::from_le_bytes([pixel[0], pixel[1], pixel[2], *pixel.get(3).unwrap_or(&0)]);
                for (i, mask) in d.masks.into_iter().enumerate() {
                    let value = if mask == 0 {
                        255
                    } else {
                        let shift = mask.trailing_zeros();
                        (((raw & mask) >> shift) as u64 * 255 / (mask >> shift) as u64) as u8
                    };
                    if i == 3 && value != 0 {
                        has_alpha = true;
                    }
                    rgba.push(value);
                }
            }
        }
        // Win32 GDI commonly leaves alpha bytes as 0 in 32bpp BITFIELDS DIBs for opaque images.
        if !has_alpha {
            for pixel in rgba.chunks_exact_mut(4) {
                pixel[3] = 255;
            }
        }
        Some(Image {
            width: d.width,
            height: d.height,
            rgba,
        })
    }

    fn encode(image: &Image) -> Option<Vec<u8>> {
        let mut output = Vec::new();
        let mut encoder = png::Encoder::new(&mut output, image.width, image.height);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);
        encoder
            .write_header()
            .ok()?
            .write_image_data(&image.rgba)
            .ok()?;
        Some(output)
    }

    pub fn resized(image: &Image, bound: u32) -> Image {
        let max = image.width.max(image.height).max(bound) as u64;
        let width = (image.width as u64 * bound as u64 / max).max(1) as u32;
        let height = (image.height as u64 * bound as u64 / max).max(1) as u32;
        let mut rgba = Vec::with_capacity((width * height * 4) as usize);
        for y in 0..height {
            for x in 0..width {
                let i = ((y * image.height / height * image.width + x * image.width / width) * 4)
                    as usize;
                rgba.extend_from_slice(&image.rgba[i..i + 4]);
            }
        }
        Image {
            width,
            height,
            rgba,
        }
    }

    pub fn entry(image: Image) -> Option<Entry> {
        Some(Entry {
            kind: Kind::Image,
            main: encode(&image)?,
            thumb: encode(&resized(&image, 72))?,
            color: None,
        })
    }

    pub fn dib(image: &Image) -> Vec<u8> {
        let mut out = vec![0; 40];
        out[..4].copy_from_slice(&40u32.to_le_bytes());
        out[4..8].copy_from_slice(&image.width.to_le_bytes());
        out[8..12].copy_from_slice(&image.height.to_le_bytes());
        out[12..16].copy_from_slice(&0x200001u32.to_le_bytes());
        for row in image.rgba.chunks_exact(image.width as usize * 4).rev() {
            for px in row.chunks_exact(4) {
                out.extend_from_slice(&[px[2], px[1], px[0], 0]);
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn classifies_whole_text() {
        for (input, expected) in [
            ("https://example.org/path", Kind::Link),
            ("http://", Kind::Text),
            ("http:///example.org", Kind::Text),
            ("#+F1234", Kind::Text),
            ("see https://example.org", Kind::Text),
            ("#a0f", Kind::Color),
            ("rgb(4, 5, 6)", Kind::Color),
            ("rgb(256, 2, 3)", Kind::Text),
            ("#112233 more", Kind::Text),
        ] {
            let item = classify(input.into());
            assert_eq!(item.kind, expected);
            assert_eq!(item.main, input.as_bytes());
            assert!(item.thumb.is_empty());
        }
        assert_eq!(classify("#a0f".into()).color, Some([170, 0, 255]));
    }
    #[test]
    fn file_list_requires_a_double_terminator() {
        let bytes: Vec<_> = "C:\\测试.txt\0D:\\file.png\0\0"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();
        assert!(wide_paths(&bytes[..bytes.len() - 2]).is_none());
        assert_eq!(
            wide_paths(&bytes).and_then(join_paths).unwrap(),
            "C:\\测试.txt\nD:\\file.png"
        );
    }

    #[test]
    fn image_round_trip_and_size_checks() {
        let im = pixels::Image {
            width: 80,
            height: 1,
            rgba: [25, 50, 75, 255].repeat(80),
        };
        let dib = pixels::dib(&im);
        assert!(pixels::valid_dib(&dib));
        assert!(!pixels::valid_dib(&dib[..dib.len() - 1]));
        let entry = pixels::entry(pixels::decode_dib(&dib).unwrap()).unwrap();
        assert_eq!(entry.kind, Kind::Image);
        assert!(pixels::valid_png(&entry.main));
        assert_eq!(pixels::decode_png(&entry.main).unwrap().rgba, im.rgba);
        assert_eq!(pixels::decode_png(&entry.thumb).unwrap().width, 72);
        let mut oversize = entry.main;
        oversize[16..20].copy_from_slice(&u32::MAX.to_be_bytes());
        assert!(!pixels::valid_png(&oversize));
    }

    #[test]
    fn privacy_is_fail_closed() {
        assert!(excluded(true, false, None));
        assert!(excluded(false, true, None));
        assert!(excluded(false, false, Some(None)));
        assert!(excluded(false, false, Some(Some(0))));
        assert!(!excluded(false, false, Some(Some(1))));
        assert!(!excluded(false, false, None));
    }

    #[test]
    fn dib_supports_rgb24_rgb32_bitfields_v5_profiles_and_top_down() {
        // 24bpp BI_RGB (3x2, stride = 12 with 3-byte row padding, bottom-up).
        let mut rgb24 = vec![0; 40];
        rgb24[0..4].copy_from_slice(&40u32.to_le_bytes());
        rgb24[4..8].copy_from_slice(&3i32.to_le_bytes());
        rgb24[8..12].copy_from_slice(&2i32.to_le_bytes());
        rgb24[12..16].copy_from_slice(&0x180001u32.to_le_bytes());
        // Bottom row (y=1 in RGBA): BGR pixels + 3 padding bytes
        rgb24.extend_from_slice(&[1, 2, 3, 4, 5, 6, 7, 8, 9, 0, 0, 0]);
        // Top row (y=0 in RGBA)
        rgb24.extend_from_slice(&[10, 20, 30, 40, 50, 60, 70, 80, 90, 0, 0, 0]);
        let img24 = pixels::decode_dib(&rgb24).unwrap();
        assert_eq!(img24.width, 3);
        assert_eq!(img24.height, 2);
        assert_eq!(
            img24.rgba,
            [
                30, 20, 10, 255, 60, 50, 40, 255, 90, 80, 70, 255, 3, 2, 1, 255, 6, 5, 4, 255, 9,
                8, 7, 255,
            ]
        );

        // 32bpp BI_RGB with zero alpha bytes and top-down negative height.
        let mut rgb32 = vec![0; 40];
        rgb32[0..4].copy_from_slice(&40u32.to_le_bytes());
        rgb32[4..8].copy_from_slice(&2i32.to_le_bytes());
        rgb32[8..12].copy_from_slice(&(-2i32).to_le_bytes());
        rgb32[12..16].copy_from_slice(&0x200001u32.to_le_bytes());
        rgb32.extend_from_slice(&[11, 22, 33, 0, 44, 55, 66, 0]);
        rgb32.extend_from_slice(&[77, 88, 99, 0, 12, 34, 56, 0]);
        let img32 = pixels::decode_dib(&rgb32).unwrap();
        assert_eq!(
            img32.rgba,
            [
                33, 22, 11, 255, 66, 55, 44, 255, 99, 88, 77, 255, 56, 34, 12, 255,
            ]
        );

        // 40-byte BITMAPINFOHEADER with BI_BITFIELDS (3) + 12-byte masks + 1-entry palette.
        let mut bf40 = vec![0; 40];
        bf40[0..4].copy_from_slice(&40u32.to_le_bytes());
        bf40[4..8].copy_from_slice(&1i32.to_le_bytes());
        bf40[8..12].copy_from_slice(&(-1i32).to_le_bytes());
        bf40[12..16].copy_from_slice(&0x200001u32.to_le_bytes());
        bf40[16..20].copy_from_slice(&3u32.to_le_bytes());
        bf40[32..36].copy_from_slice(&1u32.to_le_bytes()); // biClrUsed = 1
        bf40.extend_from_slice(&0x0000_00ffu32.to_le_bytes()); // R
        bf40.extend_from_slice(&0x0000_ff00u32.to_le_bytes()); // G
        bf40.extend_from_slice(&0x00ff_0000u32.to_le_bytes()); // B
        bf40.extend_from_slice(&[0, 0, 0, 0]); // 4-byte palette entry
        bf40.extend_from_slice(&[100, 150, 200, 0]); // RGBX pixel
        let img40 = pixels::decode_dib(&bf40).unwrap();
        assert_eq!(img40.rgba, [100, 150, 200, 255]);

        // 124-byte BITMAPV5HEADER with BI_BITFIELDS, embedded ICC profile at end, and all-0 alpha.
        let mut v5 = vec![0; 124];
        v5[0..4].copy_from_slice(&124u32.to_le_bytes());
        v5[4..8].copy_from_slice(&1i32.to_le_bytes());
        v5[8..12].copy_from_slice(&(-2i32).to_le_bytes());
        v5[12..16].copy_from_slice(&0x200001u32.to_le_bytes());
        v5[16..20].copy_from_slice(&3u32.to_le_bytes());
        v5[40..44].copy_from_slice(&0x00ff_0000u32.to_le_bytes());
        v5[44..48].copy_from_slice(&0x0000_ff00u32.to_le_bytes());
        v5[48..52].copy_from_slice(&0x0000_00ffu32.to_le_bytes());
        v5[52..56].copy_from_slice(&0xff00_0000u32.to_le_bytes());
        v5[56..60].copy_from_slice(&0x4d42_4544u32.to_le_bytes()); // PROFILE_EMBEDDED
        v5[112..116].copy_from_slice(&132u32.to_le_bytes()); // after 8-byte pixels
        v5[116..120].copy_from_slice(&16u32.to_le_bytes()); // profile size != 0
        v5.extend_from_slice(&[10, 20, 30, 0, 40, 50, 60, 0]);
        v5.extend_from_slice(&[0xaa; 16]); // ICC profile payload
        let img_v5 = pixels::decode_dib(&v5).unwrap();
        assert_eq!(img_v5.rgba, [30, 20, 10, 255, 60, 50, 40, 255]);

        // BITMAPV5HEADER with non-zero alpha preserves real alpha values.
        v5[124 + 3] = 128;
        let img_v5_alpha = pixels::decode_dib(&v5).unwrap();
        assert_eq!(img_v5_alpha.rgba, [30, 20, 10, 128, 60, 50, 40, 0]);
    }

    #[test]
    fn picks_image_over_text_and_handles_write_origins() {
        let dib = pixels::dib(&pixels::Image {
            width: 2,
            height: 2,
            rgba: [10, 20, 30, 255].repeat(4),
        });
        let text: Vec<u8> = "https://example.org/image.png\0"
            .encode_utf16()
            .flat_map(u16::to_le_bytes)
            .collect();

        // Corrupt PNG falls back to DIB rather than falling through to URL text.
        let entry = pick_entry(
            [
                (Format::Png, b"\x89PNG\r\n\x1a\n\0\0\0\rIHDRbad".as_slice()),
                (Format::Dib, dib.as_slice()),
                (Format::Text, text.as_slice()),
            ],
            1024 * 1024,
        )
        .unwrap();
        assert_eq!(entry.kind, Kind::Image);
        assert!(!entry.thumb.is_empty());

        // Replay from history carries self-write exclusion and does not re-ingest.
        assert!(excluded(true, false, None));
        assert!(prepare_write_entry(WriteOrigin::Replay, Format::Dib, &dib, 1024 * 1024).is_none());

        // New capture / color / OCR copies ingest once and respect size limit.
        let new_img =
            prepare_write_entry(WriteOrigin::NewCopy, Format::Dib, &dib, 1024 * 1024).unwrap();
        assert_eq!(new_img.kind, Kind::Image);
        let new_txt =
            prepare_write_entry(WriteOrigin::NewCopy, Format::Text, &text, 1024 * 1024).unwrap();
        assert_eq!(new_txt.kind, Kind::Link);
        assert!(prepare_write_entry(WriteOrigin::NewCopy, Format::Dib, &dib, 10).is_none());
    }
}

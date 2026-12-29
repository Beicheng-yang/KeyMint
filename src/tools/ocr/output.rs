//! RapidOcrOnnx 1.2.3 日志解析和长图行框合并。
//! 作者：yangyang

use std::{collections::BTreeMap, fmt, fs, io::BufWriter, path::Path};

pub(super) const PADDING: i64 = 50;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Point {
    pub x: u32,
    pub y: u32,
}

/// 原图像素坐标，四条边均包含在矩形内。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Rect {
    pub left: u32,
    pub top: u32,
    pub right: u32,
    pub bottom: u32,
}

#[derive(Debug)]
pub(crate) struct OcrLine {
    /// 左上、右上、右下、左下，使用原图像素坐标。
    #[cfg_attr(not(test), expect(dead_code, reason = "供第二阶段定位截图原文"))]
    pub quad: [Point; 4],
    pub rect: Rect,
    pub text: String,
    /// 字符置信度的均值。引擎未提供有效分数时为 None。
    pub score: Option<f32>,
}

#[derive(Debug, Default)]
pub(crate) struct OcrOutput {
    pub full_text: String,
    pub lines: Vec<OcrLine>,
    /// 正文完整，至少有一段缺少可信行框，此时 lines 为空。
    pub geometry_degraded: bool,
}

#[derive(Debug)]
pub(crate) enum OcrError {
    NoText,
    Engine(String),
}

impl fmt::Display for OcrError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoText => f.write_str("未识别到文字"),
            Self::Engine(message) => f.write_str(message),
        }
    }
}

impl OcrOutput {
    pub(super) fn require_text(self) -> Result<Self, OcrError> {
        if self.full_text.is_empty() {
            Err(OcrError::NoText)
        } else {
            Ok(self)
        }
    }
}

#[derive(Clone, Copy)]
pub(super) struct ImageArea {
    pub width: u32,
    pub height: u32,
    pub top: u32,
}

pub(super) fn parse_process_output(
    failure: Option<(&dyn fmt::Display, &[u8])>,
    stdout: &[u8],
    area: ImageArea,
) -> Result<OcrOutput, String> {
    if let Some((status, stderr)) = failure {
        let details = if stderr.is_empty() { stdout } else { stderr };
        return Err(format!(
            "识字引擎退出（{status}）。{}",
            String::from_utf8_lossy(details).trim()
        ));
    }
    parse_log(&String::from_utf8_lossy(stdout), area)
}

#[derive(Default)]
struct LogLine<'a> {
    quad: Option<[Point; 4]>,
    text: Option<&'a str>,
    score: Option<f32>,
}

fn indexed<'a>(line: &'a str, prefix: &str) -> Option<(usize, &'a str)> {
    let (index, value) = line.strip_prefix(prefix)?.split_once(']')?;
    Some((index.parse().ok()?, value))
}

fn parse_log(log: &str, area: ImageArea) -> Result<OcrOutput, String> {
    let mut rows = BTreeMap::<usize, LogLine<'_>>::new();
    let mut end = 0;
    let mut body = None;
    for line in log.split_inclusive('\n') {
        end += line.len();
        let line = line.trim_end_matches(['\r', '\n']);
        if line
            .strip_prefix("FullDetectTime(")
            .is_some_and(|tail| tail.ends_with("ms)"))
        {
            body = Some(&log[end..]);
            break;
        }
        if let Some((index, value)) = indexed(line, "TextBox[") {
            rows.entry(index).or_default().quad = parse_quad(value, area);
        } else if let Some((index, value)) = indexed(line, "textLine[") {
            rows.entry(index).or_default().text = value
                .strip_prefix('(')
                .and_then(|text| text.strip_suffix(')'));
        } else if let Some((index, value)) = indexed(line, "textScores[") {
            rows.entry(index).or_default().score = parse_score(value);
        }
    }
    let body = body
        .filter(|body| !body.is_empty())
        .ok_or("识字引擎未返回结果。")?;
    let full_text = body.trim().to_owned();
    let recognized = rows.into_values().filter_map(|row| {
        let text = row.text?;
        (!text.trim().is_empty()).then_some((text, row.quad, row.score))
    });
    if full_text.is_empty() {
        return if recognized.count() == 0 {
            Ok(OcrOutput::default())
        } else {
            Err("识字引擎未返回正文。".into())
        };
    }

    let lines: Option<Vec<_>> = recognized
        .map(|(text, quad, score)| {
            let quad = quad?;
            let rect = Rect {
                left: quad.iter().map(|p| p.x).min().unwrap(),
                top: quad.iter().map(|p| p.y).min().unwrap(),
                right: quad.iter().map(|p| p.x).max().unwrap(),
                bottom: quad.iter().map(|p| p.y).max().unwrap(),
            };
            Some(OcrLine {
                quad,
                rect,
                text: text.to_owned(),
                score,
            })
        })
        .collect();
    let lines = lines.filter(|lines| {
        full_text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(str::trim)
            .eq(lines.iter().map(|line| line.text.trim()))
    });
    let geometry_degraded = lines.is_none();
    let lines = lines.unwrap_or_default();
    Ok(OcrOutput {
        full_text,
        lines,
        geometry_degraded,
    })
}

fn parse_quad(value: &str, area: ImageArea) -> Option<[Point; 4]> {
    let (_, points) = value.strip_prefix("(+padding)[score(")?.split_once("),")?;
    let mut points = points
        .strip_prefix("[x: ")?
        .strip_suffix("]]")?
        .split("], [x: ");
    let mut quad = [Point { x: 0, y: 0 }; 4];
    for point in &mut quad {
        let (x, y) = points.next()?.split_once(", y: ")?;
        point.x = unpad(x, area.width)?;
        point.y = unpad(y, area.height)? + area.top;
    }
    if points.next().is_some() {
        return None;
    }
    // 贴边钳制可以使一个角退化，整行仍须保持非零面积和凸性。
    let turns = std::array::from_fn::<_, 4, _>(|i| {
        let [a, b, c] = [quad[i], quad[(i + 1) % 4], quad[(i + 2) % 4]];
        let (abx, aby) = (
            i64::from(b.x) - i64::from(a.x),
            i64::from(b.y) - i64::from(a.y),
        );
        let (bcx, bcy) = (
            i64::from(c.x) - i64::from(b.x),
            i64::from(c.y) - i64::from(b.y),
        );
        abx * bcy - aby * bcx
    });
    (turns.iter().all(|&turn| turn >= 0) && turns.iter().any(|&turn| turn > 0)).then_some(quad)
}

fn unpad(value: &str, size: u32) -> Option<u32> {
    let value = i64::from(value.parse::<i32>().ok()?);
    let size = i64::from(size);
    // 上游已反缩放，并且始终将坐标限制在填充后的图像内。
    (0..size + 2 * PADDING)
        .contains(&value)
        .then(|| (value - PADDING).clamp(0, size - 1) as u32)
}

fn parse_score(value: &str) -> Option<f32> {
    let scores = value.strip_prefix('{')?.strip_suffix('}')?;
    let (mut sum, mut count) = (0.0, 0);
    for score in scores.split(',') {
        let score = score.trim().parse::<f32>().ok()?;
        if !(0.0..=1.0).contains(&score) {
            return None;
        }
        sum += score;
        count += 1;
    }
    Some(sum / count as f32)
}

#[derive(Default)]
struct StripMerge {
    output: OcrOutput,
    previous: Vec<usize>,
    previous_bottom: u32,
}

impl StripMerge {
    fn push(&mut self, area: ImageArea, strip: OcrOutput) {
        let lines = &mut self.output.lines;
        if strip.geometry_degraded {
            self.output.geometry_degraded = true;
            append_text(
                &mut self.output.full_text,
                lines.drain(..).map(|line| line.text),
            );
            append_text(&mut self.output.full_text, [strip.full_text]);
            self.previous.clear();
        } else {
            let matches = match_overlap(
                lines,
                &self.previous,
                &strip.lines,
                area.top,
                self.previous_bottom,
            );
            self.previous = strip
                .lines
                .into_iter()
                .zip(matches)
                .map(|(line, matched)| {
                    if let Some(index) = matched {
                        let old = &lines[index];
                        let old_edge = self.previous_bottom - old.rect.bottom <= 2;
                        let new_edge = line.rect.top - area.top <= 2;
                        if (!new_edge, line.score) > (!old_edge, old.score) {
                            lines[index] = line;
                        }
                        index
                    } else {
                        let index = lines.len();
                        lines.push(line);
                        index
                    }
                })
                .collect();
        }
        self.previous_bottom = area.top + area.height - 1;
    }

    fn finish(mut self) -> OcrOutput {
        let output = &mut self.output;
        append_text(
            &mut output.full_text,
            output.lines.iter().map(|line| line.text.as_str()),
        );
        if output.geometry_degraded {
            output.lines.clear();
        }
        self.output
    }
}

fn append_text(text: &mut String, lines: impl IntoIterator<Item = impl AsRef<str>>) {
    for line in lines {
        if !text.is_empty() {
            text.push('\n');
        }
        text.push_str(line.as_ref());
    }
}

fn normalize(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn match_overlap(
    lines: &[OcrLine],
    previous: &[usize],
    next: &[OcrLine],
    top: u32,
    bottom: u32,
) -> Vec<Option<usize>> {
    let mut matches = vec![None; next.len()];
    if top > bottom {
        return matches;
    }
    let next_overlap: Vec<_> = next
        .iter()
        .enumerate()
        .filter(|(_, line)| line.rect.top <= bottom)
        .map(|(index, line)| (index, line.rect, normalize(&line.text)))
        .collect();
    let mut candidates = Vec::new();
    for (p, &index) in previous.iter().enumerate() {
        let old = &lines[index];
        if old.rect.bottom < top {
            continue;
        }
        let normalized = normalize(&old.text);
        for (n, rect, text) in &next_overlap {
            if normalized == *text {
                if let Some(iou) = overlap(old.rect, *rect) {
                    candidates.push((iou, p, *n));
                }
            }
        }
    }
    // 先匹配重合度最高的框，每片中的一行只参与一次匹配。
    candidates.sort_by(|a, b| b.0.total_cmp(&a.0));
    let mut used = vec![false; previous.len()];
    for (_, p, n) in candidates {
        if !used[p] && matches[n].is_none() {
            used[p] = true;
            matches[n] = Some(previous[p]);
        }
    }
    matches
}

fn overlap(a: Rect, b: Rect) -> Option<f64> {
    let (x0, x1) = (a.left.max(b.left), a.right.min(b.right));
    let (y0, y1) = (a.top.max(b.top), a.bottom.min(b.bottom));
    if x0 > x1 || y0 > y1 {
        return None;
    }
    let span = |lo, hi| f64::from(hi - lo) + 1.0;
    let (aw, ah) = (span(a.left, a.right), span(a.top, a.bottom));
    let (bw, bh) = (span(b.left, b.right), span(b.top, b.bottom));
    let (width, height) = (span(x0, x1), span(y0, y1));
    let intersection = width * height;
    let iou = intersection / (aw * ah + bw * bh - intersection);
    (iou >= 0.5 || (height / ah.min(bh) >= 0.65 && width / aw.max(bw) >= 0.65)).then_some(iou)
}

pub(super) fn recognize_strips(
    image: &[u8],
    path: &Path,
    mut recognize: impl FnMut(ImageArea) -> Result<OcrOutput, String>,
) -> Result<OcrOutput, String> {
    const HEIGHT: usize = 1280;
    const OVERLAP: usize = 80;
    let mut reader = png::Decoder::new(image)
        .read_info()
        .map_err(|e| e.to_string())?;
    let info = reader.info();
    let (width, height) = (info.width, info.height as usize);
    let stride = width as usize * 3;
    if height <= HEIGHT {
        fs::write(path, image).map_err(|e| e.to_string())?;
        return recognize(ImageArea {
            width,
            height: height as u32,
            top: 0,
        });
    }
    // 引擎会缩小长边，按行解码分段可保留长图中的文字像素。
    let mut pixels = Vec::with_capacity(stride * HEIGHT);
    let mut merged = StripMerge::default();
    let mut y = 0;
    while y < height {
        while y < height && pixels.len() < stride * HEIGHT {
            let row = reader
                .next_row()
                .map_err(|e| e.to_string())?
                .ok_or("长截图行数据不完整。")?;
            pixels.extend_from_slice(row.data());
            y += 1;
        }
        let file = fs::File::create(path).map_err(|e| e.to_string())?;
        let strip_height = pixels.len() / stride;
        let area = ImageArea {
            width,
            height: strip_height as u32,
            top: (y - strip_height) as u32,
        };
        let mut encoder = png::Encoder::new(BufWriter::new(file), width, area.height);
        encoder.set_color(png::ColorType::Rgb);
        encoder.set_depth(png::BitDepth::Eight);
        let mut writer = encoder.write_header().map_err(|e| e.to_string())?;
        writer
            .write_image_data(&pixels)
            .map_err(|e| e.to_string())?;
        writer.finish().map_err(|e| e.to_string())?;
        merged.push(area, recognize(area)?);
        if y < height {
            pixels.copy_within(stride * (HEIGHT - OVERLAP).., 0);
            pixels.truncate(stride * OVERLAP);
        }
    }
    Ok(merged.finish())
}

#[cfg(test)]
mod tests {
    use super::*;

    const AREA: ImageArea = ImageArea {
        width: 320,
        height: 1280,
        top: 0,
    };
    const FOOTER: &str = "=====End detect=====\nFullDetectTime(634.671000ms)\n";

    fn fixture(rows: &[(u32, u32, u32, &str, &str)]) -> String {
        let mut log = String::from("=====Start detect=====\n");
        for (i, &(x, top, bottom, _, _)) in rows.iter().enumerate() {
            let right = x + 80;
            log.push_str(&format!(
                "TextBox[{i}](+padding)[score(0.931597),[x: {x}, y: {top}], [x: {right}, y: {top}], [x: {right}, y: {bottom}], [x: {x}, y: {bottom}]]\n"
            ));
        }
        for (i, &(_, _, _, text, scores)) in rows.iter().enumerate() {
            log.push_str(&format!("textLine[{i}]({text})\n"));
            if !scores.is_empty() {
                log.push_str(&format!("textScores[{i}]{{{scores}}}\n"));
            }
        }
        log.push_str(FOOTER);
        for &(_, _, _, text, _) in rows {
            log.push_str(text);
            log.push('\n');
        }
        log.push('\n');
        log
    }

    #[test]
    fn rapid_123_uses_indexed_rows_outer_parentheses_and_character_scores() {
        let log = concat!(
            "=====Start detect=====\r\n",
            "ScaleParam(sw:420,sh:1380,dw:416,dh:1376,0.990476,0.997101)\r\n",
            "---------- step: dbNet getTextBoxes ----------\r\n",
            "dbNetTime(60.141000ms)\r\n",
            "TextBox[1](+padding)[score(0.913281),[x: 65, y: 105], [x: 156, y: 105], [x: 156, y: 130], [x: 65, y: 130]]\r\n",
            "TextBox[0](+padding)[score(0.937268),[x: 60, y: 70], [x: 150, y: 72], [x: 148, y: 90], [x: 58, y: 88]]\r\n",
            "---------- step: crnnNet getTextLine ----------\r\n",
            "textLine[0](中英混排 (KeyMint(v1.4))：OK?)\r\n",
            "textScores[0]{0.9 ,0.8 ,1}\r\n",
            "crnnTime[0](30.122000ms)\r\n",
            "textLine[1](FullDetectTime(42ms))\r\n",
            "textScores[1]{0.8}\r\n",
            "=====End detect=====\r\n",
            "FullDetectTime(173.995000ms)\r\n",
            "中英混排 (KeyMint(v1.4))：OK?\r\n",
            "FullDetectTime(42ms)\r\n\r\n",
        );
        let output = parse_log(log, AREA).unwrap();
        assert!(!output.geometry_degraded);
        assert_eq!(
            output.full_text,
            "中英混排 (KeyMint(v1.4))：OK?\r\nFullDetectTime(42ms)"
        );
        assert_eq!(output.lines.len(), 2);
        assert_eq!(
            output.lines[0].quad,
            [
                Point { x: 10, y: 20 },
                Point { x: 100, y: 22 },
                Point { x: 98, y: 40 },
                Point { x: 8, y: 38 },
            ]
        );
        assert_eq!(
            output.lines[0].rect,
            Rect {
                left: 8,
                top: 20,
                right: 100,
                bottom: 40
            }
        );
        assert_eq!(output.lines[0].text, "中英混排 (KeyMint(v1.4))：OK?");
        assert!((output.lines[0].score.unwrap() - 0.9).abs() < 1e-6);
        assert_eq!(output.lines[1].rect.top, 55);
        assert_eq!(output.lines[1].text, "FullDetectTime(42ms)");
        assert_eq!(output.lines[1].score, Some(0.8));
    }

    #[test]
    fn clamps_outside_image_pixels_after_removing_padding_and_before_offset() {
        let area = ImageArea {
            top: 1200,
            width: 75,
            height: 100,
        };
        let text = fixture(&[(48, 47, 156, "接边", "")]);
        let output = parse_log(&text, area).unwrap();
        assert_eq!(
            output.lines[0].quad,
            [
                Point { x: 0, y: 1200 },
                Point { x: 74, y: 1200 },
                Point { x: 74, y: 1299 },
                Point { x: 0, y: 1299 },
            ]
        );
    }

    #[test]
    fn keeps_lines_with_absent_or_invalid_confidence() {
        let log = fixture(&[(60, 60, 80, "缺分", ""), (60, 90, 110, "坏分", "NaN")]);
        let output = parse_log(&log, AREA).unwrap();
        assert_eq!(output.lines.len(), 2);
        assert!(output.lines.iter().all(|line| line.score.is_none()));
    }

    #[test]
    fn degrades_if_geometry_is_missing_or_untrustworthy() {
        let good = fixture(&[(60, 60, 80, "完整 (文本)", "0.85")]);
        for log in [
            good.replacen("TextBox[0]", "TextBox[9]", 1),
            good.replace("textLine[0](完整 (文本))", "textLine[0](正文不匹配)"),
            good.replace("y: 80", "y: 60"),
            good.replace("x: 140", "x: 9999"),
            good.replace(
                "[x: 140, y: 80], [x: 60, y: 80]",
                "[x: 60, y: 80], [x: 140, y: 80]",
            ),
            format!("{FOOTER}完整 (文本)\n"),
        ] {
            let output = parse_log(&log, AREA).unwrap();
            assert_eq!(output.full_text, "完整 (文本)");
            assert!(output.geometry_degraded);
            assert!(output.lines.is_empty());
        }
    }

    #[test]
    fn rejects_failed_or_incomplete_execution() {
        let log = fixture(&[(60, 60, 80, "过期正文", "0.9")]);
        let error =
            parse_process_output(Some((&7, b"model failed")), log.as_bytes(), AREA).unwrap_err();
        assert_eq!(
            OcrError::Engine(error).to_string(),
            "识字引擎退出（7）。model failed",
        );
        assert_eq!(
            parse_process_output(Some((&7, b"")), b"model failed", AREA).unwrap_err(),
            "识字引擎退出（7）。model failed",
        );
        for log in ["", "starting", FOOTER] {
            assert_eq!(
                parse_process_output(None, log.as_bytes(), AREA).unwrap_err(),
                "识字引擎未返回结果。",
            );
        }
        let no_body = log.replace("\n过期正文\n", "\n");
        assert_eq!(
            parse_log(&no_body, AREA).unwrap_err(),
            "识字引擎未返回正文。"
        );
    }

    #[test]
    fn blank_slice_is_valid_but_blank_image_returns_no_text() {
        let mut merge = StripMerge::default();
        let second = ImageArea { top: 1200, ..AREA };
        let blank = parse_log(&fixture(&[]), AREA).unwrap();
        assert!(blank.lines.is_empty());
        assert!(!blank.geometry_degraded);
        assert!(matches!(blank.require_text(), Err(OcrError::NoText)));
        merge.push(AREA, parse_log(&fixture(&[]), AREA).unwrap());
        merge.push(
            second,
            parse_log(&fixture(&[(60, 80, 100, "后片正文", "0.9")]), second).unwrap(),
        );
        assert_eq!(merge.finish().require_text().unwrap().full_text, "后片正文");
    }

    #[test]
    fn strips_restore_image_offset_and_keep_repeated_rows_outside_overlap() {
        let first = fixture(&[
            (60, 100, 120, "重复", "0.9"),
            (60, 1245, 1266, " KEY   Mint ", "0.8"),
            (160, 1245, 1266, "key mint", "0.8"),
        ]);
        let second = fixture(&[
            (60, 50, 54, "Key Mint", "0.99"),
            (60, 53, 66, "KEY MINT", "0.95"),
            (60, 180, 200, "重复", "0.9"),
            (60, 260, 280, "失败测试", ""),
        ]);
        let mut image = Vec::new();
        let height = 1440;
        let pixels: Vec<_> = (0..height)
            .flat_map(|y| std::iter::repeat_n((y % 251) as u8, 320 * 3))
            .collect();
        {
            let mut encoder = png::Encoder::new(&mut image, 320, height);
            encoder.set_color(png::ColorType::Rgb);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&pixels)
                .unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("capture.png");
        let mut areas = Vec::new();
        let output = recognize_strips(&image, &path, |area| {
            let file = fs::File::open(&path).unwrap();
            let mut png = png::Decoder::new(file).read_info().unwrap();
            assert_eq!(png.info().height, area.height);
            assert_eq!(
                png.next_row().unwrap().unwrap().data()[0],
                (area.top % 251) as u8
            );
            areas.push((area.top, area.height));
            parse_log(if area.top == 0 { &first } else { &second }, area)
        })
        .unwrap();
        assert_eq!(areas, [(0, 1280), (1200, 240)]);
        assert_eq!(
            output.full_text,
            "重复\nKEY MINT\nkey mint\nKey Mint\n重复\n失败测试"
        );
        assert_eq!(
            output
                .lines
                .iter()
                .map(|line| line.rect.top)
                .collect::<Vec<_>>(),
            [50, 1203, 1195, 1200, 1330, 1410]
        );
        assert_eq!(output.lines[1].score, Some(0.95));
    }

    #[test]
    fn prefers_non_edge_box_then_higher_confidence() {
        let mut merge = StripMerge::default();
        let second = ImageArea { top: 1200, ..AREA };
        merge.push(
            AREA,
            parse_log(
                &fixture(&[
                    (60, 1255, 1270, "上边", "0.6"),
                    (60, 1280, 1300, "大分", "0.7"),
                    (160, 1310, 1330, "下边", "0.99"),
                ]),
                AREA,
            )
            .unwrap(),
        );
        merge.push(
            second,
            parse_log(
                &fixture(&[
                    (60, 50, 70, "上边", "0.99"),
                    (60, 80, 100, "大分", "0.9"),
                    (160, 110, 138, "下边", "0.7"),
                ]),
                second,
            )
            .unwrap(),
        );
        let output = merge.finish();
        assert_eq!(output.full_text, "上边\n大分\n下边");
        assert_eq!(output.lines[0].rect.top, 1205);
        assert_eq!(output.lines[0].score, Some(0.6));
        assert_eq!(output.lines[1].score, Some(0.9));
        assert_eq!(output.lines[2].rect.bottom, 1288);
        assert_eq!(output.lines[2].score, Some(0.7));
    }

    #[test]
    fn strip_processing_stops_when_the_engine_fails() {
        let mut image = Vec::new();
        {
            let mut encoder = png::Encoder::new(&mut image, 2, 2500);
            encoder.set_color(png::ColorType::Rgb);
            encoder
                .write_header()
                .unwrap()
                .write_image_data(&vec![0; 2 * 2500 * 3])
                .unwrap();
        }
        let dir = tempfile::tempdir().unwrap();
        let mut visited = Vec::new();
        let error = recognize_strips(&image, &dir.path().join("capture.png"), |area| {
            visited.push(area.top);
            if area.top == 0 {
                parse_log(&fixture(&[]), area)
            } else {
                parse_process_output(Some((&7, b"model failed")), b"", area)
            }
        })
        .unwrap_err();
        assert_eq!(visited, [0, 1200]);
        assert_eq!(error, "识字引擎退出（7）。model failed");
    }

    #[test]
    fn degraded_strip_preserves_all_text_and_disables_partial_geometry() {
        let mut merge = StripMerge::default();
        let middle = ImageArea { top: 1200, ..AREA };
        let end = ImageArea { top: 2400, ..AREA };
        let row = fixture(&[(60, 60, 80, "重复", "0.9")]);
        merge.push(AREA, parse_log(&row, AREA).unwrap());
        merge.push(
            middle,
            parse_log(&format!("{FOOTER}重复\n中间正文\n"), middle).unwrap(),
        );
        merge.push(end, parse_log(&row, end).unwrap());
        let output = merge.finish();
        assert!(output.geometry_degraded);
        assert_eq!(output.full_text, "重复\n重复\n中间正文\n重复");
        assert!(output.lines.is_empty());
    }
}

//! 在线与本地翻译的 JSON 协议。
//! 作者：yangyang

use super::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Serialize)]
pub(super) struct Input<'a> {
    pub id: usize,
    pub text: &'a str,
}

pub(super) fn indexed(lines: &[String]) -> Vec<Input<'_>> {
    lines
        .iter()
        .enumerate()
        .map(|(id, text)| Input { id, text })
        .collect()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Output {
    id: usize,
    text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Batch {
    translations: Vec<Output>,
}

pub(super) fn parse_batch(bytes: &[u8], count: usize) -> Result<Vec<String>> {
    let batch: Batch =
        serde_json::from_slice(bytes).map_err(|_| "翻译响应格式无效，需要 translations 数组。")?;
    if batch.translations.len() != count {
        return Err("翻译响应行数与原文不一致。".into());
    }
    let mut ordered = vec![None; count];
    for Output { id, text } in batch.translations {
        let slot = ordered.get_mut(id).ok_or("翻译响应包含越界行号。")?;
        // Each item corresponds to one OCR line. Ignore provider line breaks inside the item.
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if slot.is_some() || text.is_empty() || text.chars().any(char::is_control) {
            return Err("翻译响应包含重复行号、空译文或控制字符。".into());
        }
        *slot = Some(text);
    }
    ordered
        .into_iter()
        .collect::<Option<Vec<_>>>()
        .ok_or("翻译响应缺少译文行。".into())
}

pub(super) fn parse_custom(bytes: &[u8], count: usize) -> Result<Vec<String>> {
    let payload: Value =
        serde_json::from_slice(bytes).map_err(|_| "自定义 API 返回了无效 JSON。")?;
    let choice = &payload["choices"][0];
    if let Some(reason) = choice["finish_reason"].as_str() {
        if reason != "stop" {
            return Err("自定义 API 未完整返回译文，请缩小选区或检查模型。".into());
        }
    }
    let content = choice["message"]["content"]
        .as_str()
        .ok_or("自定义 API 没有返回译文内容。")?;
    parse_batch(content.as_bytes(), count)
}

fn normalize_line(text: &str) -> Result<String> {
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if text.is_empty() || text.chars().any(char::is_control) {
        return Err("免配在线服务返回了空译文或控制字符。".into());
    }
    Ok(text)
}

pub(super) fn parse_volcengine(bytes: &[u8]) -> Result<String> {
    let payload: Value =
        serde_json::from_slice(bytes).map_err(|_| "免配在线服务返回了无效 JSON。")?;
    if let Some(code) = payload["base_resp"]["status_code"].as_i64() {
        if code != 0 {
            return Err("免配在线服务返回错误状态。".into());
        }
    }
    let text = payload["translation"]
        .as_str()
        .ok_or("免配在线服务没有返回译文。")?;
    normalize_line(text)
}

pub(super) fn parse_mymemory(bytes: &[u8]) -> Result<String> {
    let payload: Value =
        serde_json::from_slice(bytes).map_err(|_| "免配在线服务返回了无效 JSON。")?;
    if let Some(status) = payload["responseStatus"].as_i64() {
        if status != 200 {
            return Err("免配在线服务返回错误状态。".into());
        }
    }
    if payload["quotaFinished"].as_bool() == Some(true) {
        return Err("免配在线服务今日额度已用完。".into());
    }
    let text = payload["responseData"]["translatedText"]
        .as_str()
        .ok_or("免配在线服务没有返回译文。")?;
    normalize_line(text)
}

pub(super) fn parse_free(bytes: &[u8]) -> Result<String> {
    let payload: Value =
        serde_json::from_slice(bytes).map_err(|_| "免配在线服务返回了无效 JSON。")?;
    let segments = payload[0].as_array().ok_or("免配在线服务没有返回译文。")?;
    let mut text = String::new();
    for segment in segments {
        text.push_str(segment[0].as_str().ok_or("免配在线译文片段格式无效。")?);
    }
    normalize_line(&text)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn volcengine_and_mymemory_parse_valid_lines_and_reject_errors() {
        assert_eq!(
            parse_volcengine(
                br#"{"translation":"  \u4f60\u597d\n\u4e16\u754c  ","base_resp":{"status_code":0,"status_message":""}}"#
            )
            .unwrap(),
            "你好 世界"
        );
        for invalid in [
            r#"{"translation":"ok","base_resp":{"status_code":1}}"#,
            r#"{"translation":"  ","base_resp":{"status_code":0}}"#,
            r#"{"base_resp":{"status_code":0}}"#,
            "<html>",
        ] {
            assert!(parse_volcengine(invalid.as_bytes()).is_err());
        }

        assert_eq!(
            parse_mymemory(
                br#"{"responseData":{"translatedText":"\u8bbe\u7f6e"},"quotaFinished":false,"responseStatus":200}"#
            )
            .unwrap(),
            "设置"
        );
        for invalid in [
            r#"{"responseData":{"translatedText":"ok"},"responseStatus":429}"#,
            r#"{"responseData":{"translatedText":"ok"},"quotaFinished":true,"responseStatus":200}"#,
            r#"{"responseData":{"translatedText":" "},"responseStatus":200}"#,
            "not json",
        ] {
            assert!(parse_mymemory(invalid.as_bytes()).is_err());
        }
    }

    #[test]
    fn free_joins_sentences_and_rejects_partial_responses() {
        assert_eq!(
            parse_free(r#"[[["您好。","Hi."],["再见。","Bye."]],null,"en"]"#.as_bytes()).unwrap(),
            "您好。再见。"
        );
        for invalid in ["null", "[[]]", r#"[[["ok"],[null]]]"#, "<html>"] {
            assert!(parse_free(invalid.as_bytes()).is_err());
        }
    }

    #[test]
    fn custom_reorders_by_id_and_rejects_truncation() {
        let inputs = ["first".into(), "second".into()];
        assert_eq!(serde_json::to_value(indexed(&inputs)).unwrap()[1]["id"], 1);
        let content = r#"{"translations":[{"id":1,"text":"第二行"},{"id":0,"text":"第一行"}]}"#;
        let payload = |reason| {
            json!({"choices":[{"message":{"content":content},"finish_reason":reason}]}).to_string()
        };
        assert_eq!(
            parse_custom(payload("stop").as_bytes(), 2).unwrap(),
            ["第一行", "第二行"]
        );
        assert!(parse_custom(payload("length").as_bytes(), 2).is_err());
    }

    #[test]
    fn batch_rejects_missing_duplicate_invalid_and_blank_rows() {
        for invalid in [
            r#"{"translations":[{"id":0,"text":"a"}]}"#,
            r#"{"translations":[{"id":0,"text":"a"},{"id":0,"text":"b"}]}"#,
            r#"{"translations":[{"id":2,"text":"a"},{"id":0,"text":"b"}]}"#,
            r#"{"translations":[{"id":0,"text":"a"},{"id":1,"text":" "}]}"#,
        ] {
            assert!(parse_batch(invalid.as_bytes(), 2).is_err());
        }
    }
}

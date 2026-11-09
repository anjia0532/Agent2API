//! 插件 multipart 信封只承载内联文件；此层不读本地路径、不拉取外部 URL。
//!
//! ── 为什么要解析两遍 ────────────────────────────────────────
//! 信封的**校验与解码**只写一份（[`parse`]），但「怎么把它装成 multipart
//! 表单」取决于出网栈：reqwest 与 wreq 各有一套 `Form` / `Part` 类型
//! （wreq 是 reqwest 的硬分叉，不是 re-export）。所以这里是
//! `parse`（一份口径）+ 两个薄装配函数，字段名 / 上限 / 大小检查全在 `parse`
//! 里，两条栈拿到的字节完全相同。
//!
//! 谁会走 wreq 那条：只有指纹档位非 Off 的家（当前仅 WorkBuddy）。它的对话
//! 链路本身不吃 multipart（对话是 JSON），但 `TransportRequest` 是共用形态，
//! 不能因为「今天用不到」就让装配函数缺一条腿 —— 缺了会在将来某次组合里
//! 变成编译期之外的运行期错配。

use base64::Engine;
use serde::Deserialize;
use serde_json::Value;

#[derive(Deserialize)]
struct File {
    field: String,
    filename: String,
    content_type: String,
    base64: String,
}

/// 解析后的信封：`(普通字段, 文件)`
struct Envelope {
    fields: Vec<(String, String)>,
    files: Vec<(File, Vec<u8>)>,
}

fn safe_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 256
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"._-[]".contains(&byte))
}

/// 校验并解码信封（两条出网栈共用；口径与拆分前逐字相同）。
fn parse(payload: &str) -> Result<Envelope, String> {
    const MAX_BYTES: usize = 14 * 1024 * 1024;
    let body: Value =
        serde_json::from_str(payload).map_err(|_| "插件上传信封不是合法 JSON".to_string())?;
    let multipart = body
        .get("multipart")
        .filter(|value| value.is_object())
        .ok_or_else(|| "插件上传计划缺少 multipart 信封".to_string())?;
    let fields = multipart
        .get("fields")
        .and_then(Value::as_object)
        .filter(|fields| fields.len() <= 64)
        .ok_or_else(|| "插件上传字段无效".to_string())?;
    let files: Vec<File> =
        serde_json::from_value(multipart.get("files").cloned().unwrap_or(Value::Null))
            .map_err(|_| "插件上传文件列表无效".to_string())?;
    if files.is_empty() || files.len() > 16 {
        return Err("插件上传需要 1 至 16 个内联文件".to_string());
    }
    let mut total = 0usize;
    let mut plain = Vec::new();
    for (name, value) in fields {
        if !safe_token(name) {
            return Err("插件上传字段名无效".to_string());
        }
        let text = match value {
            Value::Null => continue,
            Value::String(text) => text.clone(),
            Value::Number(_) | Value::Bool(_) => value.to_string(),
            _ => return Err("插件上传字段必须是标量值".to_string()),
        };
        total = total.saturating_add(text.len());
        if total > MAX_BYTES {
            return Err("插件上传总大小超过 14 MiB".to_string());
        }
        plain.push((name.clone(), text));
    }
    let mut decoded = Vec::new();
    for file in files {
        if !safe_token(&file.field)
            || !safe_token(&file.filename)
            || file.base64.len() > MAX_BYTES * 4 / 3 + 4
        {
            return Err("插件上传文件名或大小无效".to_string());
        }
        let data = base64::engine::general_purpose::STANDARD
            .decode(&file.base64)
            .map_err(|_| "插件上传文件不是合法 base64".to_string())?;
        total = total.saturating_add(data.len());
        if data.is_empty() || total > MAX_BYTES {
            return Err("插件上传文件为空或总大小超过 14 MiB".to_string());
        }
        decoded.push((file, data));
    }
    Ok(Envelope { fields: plain, files: decoded })
}

pub(super) fn request_form(payload: &str) -> Result<reqwest::multipart::Form, String> {
    let envelope = parse(payload)?;
    let mut form = reqwest::multipart::Form::new();
    for (name, text) in envelope.fields {
        form = form.text(name, text);
    }
    for (file, data) in envelope.files {
        let part = reqwest::multipart::Part::bytes(data)
            .file_name(file.filename)
            .mime_str(&file.content_type)
            .map_err(|_| "插件上传文件类型无效".to_string())?;
        form = form.part(file.field, part);
    }
    Ok(form)
}

/// [`request_form`] 的 wreq 版本（指纹档用，装配逐项同形）。
///
/// 只在指纹档的非 JSON 请求上会被调用（当前没有任何非 Off 家走 multipart，
/// 但形态要完整 —— 见模块头）。
pub(super) fn wreq_request_form(payload: &str) -> Result<wreq::multipart::Form, String> {
    let envelope = parse(payload)?;
    let mut form = wreq::multipart::Form::new();
    for (name, text) in envelope.fields {
        form = form.text(name, text);
    }
    for (file, data) in envelope.files {
        let part = wreq::multipart::Part::bytes(data)
            .file_name(file.filename)
            .mime_str(&file.content_type)
            .map_err(|_| "插件上传文件类型无效".to_string())?;
        form = form.part(file.field, part);
    }
    Ok(form)
}

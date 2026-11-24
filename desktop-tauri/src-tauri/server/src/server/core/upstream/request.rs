//! 对话转发的**传输层**：请求发送、上游错误解析、追踪 id 生成。
//!
//! ── 本文件为什么只做传输（Agent2API 改造 W2b-T3）────────────
//! 改造前这里还有头集合、URL 拼接、system 注入与 11128/6004 的判定 ——
//! 那些全是 **workbuddy 专属知识**（X-IDE-* 头、`/v2/chat/completions`、
//! 首条消息必须是 system、11128 敏感词拦截码），已整体搬进
//! `core::providers::workbuddy`。改造后 provider 差异全部收在适配器里，
//! 本文件对「上游是哪一家」一无所知：它只认 `TransportRequest` 这个
//! **协议无关**的形态（URL + 头 + 已序列化的 body + 出口）。
//!
//! 只保留的三件事：
//!   1. `send_chat_request`：按出口取 reqwest Client 发一次请求，
//!      不读 body（SSE 需要 `bytes_stream()`）；
//!   2. `read_upstream_error`：把上游错误响应归一化成 `{code, message}`
//!      —— 「怎么读一个 HTTP 错误体」是协议层的事，与哪一家无关；
//!   3. `new_request_id`：一轮对话的追踪 id（适配器拼追踪头时用）。
//!
//! ── 出网 ────────────────────────────────────────────────────
//! 只走 `core::egress`：同一出口共用一个连接池，
//! 客户端上的 connect/read 超时也一并复用（见 egress 头部的旋钮映射）。
//!
//! ── 两条出网栈，一个响应形态（`UpstreamBody`）────────────────
//! 绝大多数 provider 走 `egress::client_for`（reqwest + rustls）。**指纹档位**
//! 非 Off 的家（当前只有 WorkBuddy，见 `core::tls_profile`）走
//! `egress::client_for_profile`（wreq + BoringSSL，ClientHello 形状可定制）。
//! 两条栈的 `Response` 是**不同 crate 的类型**，而下游（流式转发、聚合、
//! 翻译、生图、拒绝门控）只关心「状态码 + 头 + 字节流」三件事 ——
//! 于是这里把它们收敛成 [`UpstreamBody`]：
//!
//! ```text
//!   reqwest::Response ─┐
//!                      ├─→ UpstreamBody { status, headers, stream }
//!   wreq::Response   ──┘
//! ```
//!
//! 收敛点选在**传输层出口**而不是下游各处：下游七处消费点此前各自把
//! `bytes_stream()` 的错误描述成文案再折进 `io::Error`，现在这件事提前到
//! 构造 `UpstreamBody` 时做一次，输出逐字相同。

use std::time::Duration;

use bytes::Bytes;
use futures::stream::BoxStream;
use futures::StreamExt;
use serde_json::{json, Value};

use crate::server::core::egress;
use crate::server::core::proxies::ResolvedProxy;
use crate::server::core::tls_profile::TlsProfile;
use crate::server::errors::GatewayError;

/// 单次对话请求的总超时（除退避重试外的等待时间）。
///
/// 与 Node 版的差别：Node 的 proxyFetch 不设总超时（bodyTimeout: 0），
/// 完全靠客户端断开与上游主动结束。Rust 侧的 reqwest client 用
/// `read_timeout(600s)` 限制「两次数据之间」的间隔（见 core::egress 的说明），
/// 这里不再叠加总超时 —— 那会掐断长回答的 SSE 流。
pub const NO_TOTAL_TIMEOUT: Option<u64> = None;

/// 单次尝试**等待上游响应头**的上限（毫秒）。
///
/// 与 OmniProxy 的 `headers_timeout`（默认 300 秒）同义：连接建立之后、
/// 响应头到达之前的静默等待必须有个上限 —— `read_timeout` 管的是「两次数据
/// 之间」，虽然首包之前的等待也计入它，但分钟级的等待 × 重试链（同账号重发 ×
/// 换号）会把一条请求拖到几十分钟，而客户端早就等不及了。
///
/// 现在是**配置项**（设置页「请求超时 → 等待响应超时」，默认 300 秒，
/// 1–3600）：每次发送时从内存快照取一次，改完设置下一个请求就生效。
///
/// 为什么默认 300 秒是安全的：网关请求上游**恒带 `stream: true`**（见
/// `UpstreamService::forward` 的说明），响应头在 SSE 建立时就到达，
/// 与「模型思考多久」无关；非流式的长回答也走这条路径（本地聚合）。
/// 超时按传输层失败处理（502 + 既有退避重试），与连接失败同一档。
fn headers_timeout() -> Duration {
    Duration::from_millis(crate::server::config::timeout_settings().headers_ms())
}

/// 「连接中超时」的设定值（秒）：连接超时文案标注实际生效的秒数用，
/// 与设置页「请求超时 → 连接中超时」同一份配置。
fn connect_timeout_seconds() -> u64 {
    crate::server::config::timeout_settings().connect_ms() / 1000
}

/// 一次上游请求的全部素材（协议无关形态；provider 差异在构造阶段已消解）
#[derive(Clone)]
pub struct TransportRequest {
    /// 上游完整 URL（由适配器给出）
    pub url: String,
    /// 请求头（由适配器给出；不含出网代理相关）
    pub headers: Vec<(String, String)>,
    /// 已序列化的请求体（由编排层从适配器的 `plan.body` 序列化而来）
    pub payload: String,
    /// 出网代理（账号级；与 provider 无关，由编排层解析后带上）
    pub proxy: Option<ResolvedProxy>,
    /// 账号未配代理时本家是否**跟随系统代理**出网（编排层按适配器的能力位填，
    /// 默认 false = 直连）。为 true 的家见 `ProviderAdapter::system_proxy_when_unset`。
    pub system_proxy_when_unset: bool,
    /// 出网 TLS 指纹档位（由 provider id 决定，见 `core::tls_profile`）。
    ///
    /// `Off` = 走原来的 reqwest + rustls 路径，与引入本字段之前**逐字等价**
    /// （这个字段对 `Off` 档不参与任何分支，`egress::client_for` 的实现也
    /// 一行未动）。非 Off 的只有白名单里那批：WorkBuddy 两个地区（手写标定的
    /// Node 形状）+ 浏览器 / Electron 系（`wreq-util` 的 Chrome 预设）。
    pub tls_profile: TlsProfile,
}

/// 上游响应的**统一形态**：两条出网栈（reqwest / wreq）在这里合流。
///
/// 只保留下游真正需要的三件事 —— 状态码、响应头、字节流。之所以不直接
/// 暴露 `reqwest::Response` 或 `wreq::Response`：那会把「这一次用的是哪条栈」
/// 泄漏给七处消费点，而它们全都只做协议解析（SSE 分帧、聚合、翻译、生图），
/// 与 TLS 后端毫无关系。
///
/// 字段私有：状态码 / 头只能读（没有 `headers_mut`），字节流只能整体消费
/// 一次（`into_stream` 或 `text`）—— 与原来 `Response` 的用法一致。
pub struct UpstreamBody {
    status: reqwest::StatusCode,
    headers: reqwest::header::HeaderMap,
    /// 已描述成 `io::Error` 的上游字节流。
    ///
    /// 错误**在构造时**就描述成文案（`describe_error_detail` /
    /// `describe_wreq_error_detail`）：下游七处消费点此前各自做这一步，
    /// 现在提前做一次，输出逐字相同。
    stream: BoxStream<'static, Result<Bytes, std::io::Error>>,
}

/// 只打印状态与响应头；字节流不可复制，也不该在断言失败时被消费。
impl std::fmt::Debug for UpstreamBody {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpstreamBody")
            .field("status", &self.status)
            .field("headers", &self.headers)
            .finish_non_exhaustive()
    }
}

impl UpstreamBody {
    /// 上游 HTTP 状态码（`http` crate 的类型，两条栈共用同一个 crate 版本）。
    pub fn status(&self) -> reqwest::StatusCode {
        self.status
    }

    /// 上游响应头（调试采集与适配器的 `is_error_response` 读它）。
    pub fn headers(&self) -> &reqwest::header::HeaderMap {
        &self.headers
    }

    /// 取走字节流（流式转发 / 聚合 / 翻译 / 生图都走这条）。
    pub fn into_stream(self) -> BoxStream<'static, Result<Bytes, std::io::Error>> {
        self.stream
    }

    /// 把整个响应体读成文本（只服务 `read_upstream_error`）。
    ///
    /// 与 reqwest 的 `Response::text()` **逐项同口径**：非法 UTF-8 用替换字符
    /// （lossy），**读到一半出错则返回空串**。
    ///
    /// 后半句是刻意的：`reqwest::Response::text()` 内部是 `self.bytes().await?`
    /// —— 读失败直接返回 Err，调用点（`read_upstream_error`）用
    /// `unwrap_or_default()` 折成空串。这里必须复刻「出错即空串」而不是
    /// 「返回已读到的部分」，否则同一条错误响应在两条出网栈上会给出不同的
    /// `message`（一个空、一个半截），而 `message` 会进错误分类与请求日志。
    pub async fn text(self) -> String {
        let mut stream = self.stream;
        let mut bytes = Vec::new();
        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(chunk) => bytes.extend_from_slice(&chunk),
                // 与 reqwest 的 unwrap_or_default() 对齐：读到一半断了就当没读到
                Err(_) => return String::new(),
            }
        }
        String::from_utf8_lossy(&bytes).into_owned()
    }

    /// 由「状态 + 头 + 已就绪的字节流」直接构造（测试用）。
    pub fn from_stream(
        status: reqwest::StatusCode,
        headers: reqwest::header::HeaderMap,
        stream: BoxStream<'static, Result<Bytes, std::io::Error>>,
    ) -> Self {
        Self { status, headers, stream }
    }
}

impl From<reqwest::Response> for UpstreamBody {
    /// reqwest（rustls）响应的合流：错误在这里描述成文案（与改动前各消费点
    /// 自己 `.map_err(..describe_error_detail..)` 的输出逐字相同）。
    fn from(response: reqwest::Response) -> Self {
        let status = response.status();
        let headers = response.headers().clone();
        let stream = response.bytes_stream().map(|item| {
            item.map_err(|error| std::io::Error::other(egress::describe_error_detail(&error)))
        });
        Self { status, headers, stream: Box::pin(stream) }
    }
}

impl From<wreq::Response> for UpstreamBody {
    /// wreq（BoringSSL，指纹档）响应的合流：口径与 reqwest 那条逐项相同，
    /// 只有错误描述换成认 `wreq::Error` 的那份（文案形状一致，见 egress）。
    fn from(response: wreq::Response) -> Self {
        let status = response.status();
        let headers = response.headers().clone();
        let stream = response.bytes_stream().map(|item| {
            item.map_err(|error| std::io::Error::other(egress::describe_wreq_error_detail(&error)))
        });
        Self { status, headers, stream: Box::pin(stream) }
    }
}

/// 归一化后的上游错误：`{code, message}`
///
/// 非调试请求的 `message` 兜底取响应前 500 个字符，调试请求保留完整文本。
/// 适配器的 `classify_error` 收的就是本结构的 JSON 形态（`to_value`）——
/// 于是「上游错误怎么读」与「这条错误属于哪一档」彻底分开：
/// 前者是本文件（协议层），后者是适配器（provider 层）。
pub struct UpstreamErrorDetail {
    pub code: Option<i64>,
    pub message: String,
    pub payload: Option<Value>,
}

impl UpstreamErrorDetail {
    /// 适配器入参形态：`{code, message}`（键名与上游 JSON 一致，
    /// 于是适配器可以直接用 `error_body.get("code")` 读，不需要中间结构体）
    pub fn to_value(&self) -> Value {
        let mut body = self.payload.clone().filter(Value::is_object).unwrap_or_else(|| json!({}));
        if let Some(object) = body.as_object_mut() {
            if let Some(code) = self.code { object.insert("code".into(), Value::from(code)); }
            object.insert("message".into(), Value::String(self.message.clone()));
        }
        body
    }
}

/// 上游错误响应 → `{code, message}`（对照 Node 的 readUpstreamError）。
///
/// `capture`：调试模式的采集器（None = 未开启）。**必须在这里采** —— 本函数
/// 用 `text()` 把响应体整个吃掉，调用方拿不到第二份；不在这里顺手旁路，
/// 错误响应体就永远进不了调试报文（而失败现场恰恰是最需要看的那一半）。
pub async fn read_upstream_error(
    response: UpstreamBody,
    capture: Option<&crate::server::core::debug_traffic::TrafficCapture>,
) -> UpstreamErrorDetail {
    if let Some(capture) = capture {
        capture.attach_response(response.status().as_u16(), response.headers());
    }
    let text = response.text().await;
    if let Some(capture) = capture {
        capture.push(text.as_bytes());
    }
    let mut code = None;
    let mut parsed = None;
    let mut message = if capture.is_some() {
        text.clone()
    } else {
        text.chars().take(500).collect()
    };
    if let Ok(payload) = serde_json::from_str::<Value>(&text) {
        code = payload.get("code").and_then(Value::as_i64);
        // Node: `payload?.message || payload?.msg || payload?.error?.message || message`
        let candidate = payload
            .get("message")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty())
            .or_else(|| {
                payload
                    .get("msg")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
            })
            .or_else(|| {
                payload
                    .get("error")
                    .and_then(|error| error.get("message"))
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
            });
        if let Some(candidate) = candidate {
            message = candidate.to_string();
        }
        parsed = Some(payload);
    }
    UpstreamErrorDetail { code, message, payload: parsed }
}

/// 发一次上游请求（不读 body，保留原始响应给流式转发与错误解析）。
///
/// 与 `core::auth_http::send_raw` 的分工：那个把响应读成文本，用于管理接口；
/// 这个把响应原样交给调用方，SSE 需要逐块拉字节。
///
/// ── 客户端怎么选（三档 × 两栈）──────────────────────────────
/// 出口三选一与改动前完全相同：账号级代理 → 跟随系统代理（本家能力位，见
/// `TransportRequest::system_proxy_when_unset`）→ 直连。
/// 每一档再按 `plan.tls_profile` 分成两条栈：
///   · `Off`（默认，全部非 WorkBuddy 家）→ `egress::client_for*`（reqwest）；
///   · 非 Off（只有 WorkBuddy）→ `egress::client_for_profile`（wreq）。
/// 指纹档构造失败（BoringSSL 拒绝某个配置串）时 `client_for_profile` 返回
/// `None`，这里**退回 reqwest 那条** —— 指纹对不上只是可能被上游当成非官方
/// 客户端，绝不该让请求发不出去（release 是 panic=abort，更不可能 panic）。
pub async fn send_chat_request(
    plan: &TransportRequest,
) -> Result<UpstreamBody, UpstreamRequestError> {
    if let Some(client) = egress::client_for_profile(plan.proxy.as_ref(), plan.tls_profile) {
        return send_chat_with_wreq(plan, &client).await;
    }
    let client = match plan.proxy.as_ref() {
        Some(proxy) => egress::client_for(Some(proxy)),
        None if plan.system_proxy_when_unset => egress::client_for_system_proxy(),
        None => egress::client_for(None),
    };
    send_chat_with_client(plan, &client).await
}

pub(super) async fn send_chat_with_client(
    plan: &TransportRequest,
    client: &reqwest::Client,
) -> Result<UpstreamBody, UpstreamRequestError> {
    let multipart = is_multipart(plan);
    let mut builder = client.post(&plan.url);
    if multipart {
        let form = super::multipart::request_form(&plan.payload).map_err(|message| {
            UpstreamRequestError {
                message,
                reason: "上传请求构造失败".to_string(),
                safe_to_retry: false,
                network_failure: false,
            }
        })?;
        builder = builder.multipart(form);
    } else {
        builder = builder.body(plan.payload.clone());
    }
    for (key, value) in &plan.headers {
        if multipart && key.eq_ignore_ascii_case("content-type") {
            continue;
        }
        builder = builder.header(key, value);
    }
    if let Some(timeout) = NO_TOTAL_TIMEOUT {
        builder = builder.timeout(Duration::from_millis(timeout));
    }
    let via = via_label(plan);
    // 等待响应头有上限（见 headers_timeout 的说明）：超时后 future 被丢弃，
    // 上游连接随之关闭（与客户端断开时的取消是同一机制）
    let headers_budget = headers_timeout();
    match tokio::time::timeout(headers_budget, builder.send()).await {
        Ok(Ok(response)) => Ok(response.into()),
        Ok(Err(error)) => Err(transport_failure(&error, &via)),
        Err(_elapsed) => Err(headers_timeout_failure(headers_budget, &via)),
    }
}

/// [`send_chat_with_client`] 的指纹档版本（wreq + BoringSSL）。
///
/// 逐行同构，差别只有类型与错误描述函数：
///   · `.body()` / `.multipart()` / `.header()` 的调用顺序与 reqwest 版一致；
///   · 失败文案走 `egress::describe_wreq_error_detail`（与 reqwest 那份同一套
///     下钻规则、同一份输出形状）；
///   · `is_timeout` / `is_connect` / `is_builder` 在 wreq 的 `Error` 上是同名
///     方法且语义相同（见该 crate 的 `error.rs`），所以重试判定逐字照抄。
pub(super) async fn send_chat_with_wreq(
    plan: &TransportRequest,
    client: &wreq::Client,
) -> Result<UpstreamBody, UpstreamRequestError> {
    let multipart = is_multipart(plan);
    let mut builder = client.post(&plan.url);
    if multipart {
        // 插件上传信封（与 reqwest 版同一份解析、同一个上限检查）
        let form = super::multipart::wreq_request_form(&plan.payload).map_err(|message| {
            UpstreamRequestError {
                message,
                reason: "上传请求构造失败".to_string(),
                safe_to_retry: false,
                network_failure: false,
            }
        })?;
        builder = builder.multipart(form);
    } else {
        builder = builder.body(plan.payload.clone());
    }
    for (key, value) in &plan.headers {
        if multipart && key.eq_ignore_ascii_case("content-type") {
            continue;
        }
        builder = builder.header(key, value);
    }
    if let Some(timeout) = NO_TOTAL_TIMEOUT {
        builder = builder.timeout(Duration::from_millis(timeout));
    }
    let via = via_label(plan);
    let headers_budget = headers_timeout();
    match tokio::time::timeout(headers_budget, builder.send()).await {
        Ok(Ok(response)) => Ok(response.into()),
        Ok(Err(error)) => Err(wreq_transport_failure(&error, &via)),
        Err(_elapsed) => Err(headers_timeout_failure(headers_budget, &via)),
    }
}

/// 是否走插件 multipart 信封（两条栈共用同一个判定）。
fn is_multipart(plan: &TransportRequest) -> bool {
    plan.headers.iter().any(|(key, value)| {
        key.eq_ignore_ascii_case("content-type") && value.eq_ignore_ascii_case("multipart/form-data")
    })
}

/// 出口说明（失败文案用）：文案照抄 Node 的 fetchViaProxy。
fn via_label(plan: &TransportRequest) -> String {
    match &plan.proxy {
        Some(proxy) if !proxy.label.is_empty() => format!("经代理 {}", proxy.label),
        Some(proxy) => format!("经代理 {}", proxy.host),
        // 跟随系统代理的家（Antigravity）在账号未配代理时走的是系统代理，
        // 文案不能再说「直连」—— 诊断时要能一眼看出流量从哪出去（见
        // `ProviderAdapter::system_proxy_when_unset`）
        None if plan.system_proxy_when_unset => "跟随系统代理".to_string(),
        None => "直连".to_string(),
    }
}

/// 等响应头超时（两条栈共用）。
fn headers_timeout_failure(budget: Duration, via: &str) -> UpstreamRequestError {
    let seconds = budget.as_secs();
    UpstreamRequestError {
        reason: format!("等待响应超时({seconds}秒)"),
        message: format!("等待响应超时({seconds}秒，出口 {via})"),
        safe_to_retry: false,
        network_failure: true,
    }
}

/// 证书类错误判定（两条栈共用同一条判据）。
///
/// 判据是**错误链文案**而不是错误类型：reqwest 与 wreq 都把 rustls /
/// BoringSSL 的验证失败包在若干层 source 里，各自的类型层次不同，但末端的
/// 文案都来自同一族实现（`certificate` / `invalid peer` / `unknownissuer` /
/// `certnotvalid`）。这样两条栈共用一份判据，不会出现「换了 TLS 后端就
/// 把证书错误误判成网络抖动」。
fn is_certificate_error(chain: &[String]) -> bool {
    chain.iter().any(|message| {
        let message = message.to_ascii_lowercase();
        message.contains("certificate")
            || message.contains("invalid peer")
            || message.contains("unknownissuer")
            || message.contains("certnotvalid")
    })
}

/// 把错误链摊平成文本列表（证书判据用）。
fn error_chain(error: &(dyn std::error::Error + 'static)) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current: Option<&(dyn std::error::Error + 'static)> = Some(error);
    while let Some(error) = current {
        parts.push(error.to_string());
        current = error.source();
    }
    parts
}

/// reqwest 传输层失败 → 统一错误（文案与判据与改动前逐字相同）。
fn transport_failure(error: &reqwest::Error, via: &str) -> UpstreamRequestError {
    // `send()` 阶段的超时只可能来自连接（等待响应头由外层计时器管，
    // 它的预算 ≤ 客户端 read_timeout，见 egress 的说明）：此时错误链
    // 对用户没有信息量（就是「没连上」），文案直接给设置页的旋钮名
    // 与实际生效的秒数；其余（ECONNREFUSED、代理鉴权失败、DNS…）
    // 保留根因与出口说明，便于判断是不是代理配错了
    let reason = if error.is_timeout() {
        format!("连接中超时({}秒)", connect_timeout_seconds())
    } else {
        "上游连接失败".to_string()
    };
    let message = if error.is_timeout() {
        format!("连接中超时({}秒，出口 {via})", connect_timeout_seconds())
    } else {
        format!(
            "上游请求失败（{via}）: {}",
            egress::describe_error_detail(error)
        )
    };
    let safe_to_retry = error.is_connect() || error.is_builder();
    let certificate_error = is_certificate_error(&error_chain(error));
    let network_failure = !certificate_error && !error.is_builder() && (error.is_connect() || error.is_timeout());
    UpstreamRequestError { message, reason, safe_to_retry, network_failure }
}

/// wreq 传输层失败 → 统一错误（与 [`transport_failure`] 逐条同义）。
fn wreq_transport_failure(error: &wreq::Error, via: &str) -> UpstreamRequestError {
    let reason = if error.is_timeout() {
        format!("连接中超时({}秒)", connect_timeout_seconds())
    } else {
        "上游连接失败".to_string()
    };
    let message = if error.is_timeout() {
        format!("连接中超时({}秒，出口 {via})", connect_timeout_seconds())
    } else {
        format!(
            "上游请求失败（{via}）: {}",
            egress::describe_wreq_error_detail(error)
        )
    };
    let safe_to_retry = error.is_connect() || error.is_builder();
    let certificate_error = is_certificate_error(&error_chain(error));
    let network_failure = !certificate_error && !error.is_builder() && (error.is_connect() || error.is_timeout());
    UpstreamRequestError { message, reason, safe_to_retry, network_failure }
}

/// 传输层失败（统一收敛成 502，与 Node 的 fetchViaProxy 一致）
#[derive(Clone, Debug)]
pub struct UpstreamRequestError {
    pub message: String,
    /// 简短原因（重试链里「这次为什么重试」的展示文案）：
    /// 「连接中超时(N秒)」/「等待响应超时(N秒)」/「上游连接失败」。
    /// `message` 是最终失败的详细文案（带出口说明），这里是它的简短形态。
    pub reason: String,
    /// 只有请求尚未写出（建连或构造失败）才允许非幂等的生图自动重试。
    pub safe_to_retry: bool,
    pub network_failure: bool,
}

impl UpstreamRequestError {
    pub fn to_gateway_error(&self) -> GatewayError {
        let error = GatewayError::with_status(502, self.message.clone());
        if self.safe_to_retry { error } else { error.with_code("upstream_submission_unconfirmed") }
    }
}

/// 生成一轮对话的追踪 id（对应 Node 的 `randomUUID()`）。
///
/// 用 RFC 4122 v4 形态：上游会把 X-Request-ID 记进服务端日志，
/// 保持标准 UUID 形态便于与官方客户端的行为对齐（也便于下游按 UUID 解析）。
/// 随机源取自 `RandomState`（由 OS 随机种子初始化）+ 进程内计数器 + 纳秒时钟，
/// 三者拼出的 id 在单机排障场景足够唯一 —— 它不是安全凭证，不用引 rand 依赖。
pub fn new_request_id() -> String {
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let mut bytes = [0u8; 16];
    let mix = |label: &[u8], salt: u64| -> u64 {
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write(label);
        hasher.write_u64(salt);
        hasher.finish()
    };
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_nanos() as u64)
        .unwrap_or(0);
    let pid = std::process::id() as u64;
    let first = mix(b"wb-request-id-a", nanos ^ pid);
    let second = mix(b"wb-request-id-b", counter.wrapping_mul(0x9E37_79B9_7F4A_7C15));
    bytes[..8].copy_from_slice(&first.to_be_bytes());
    bytes[8..].copy_from_slice(&second.to_be_bytes());
    // 版本位 4 + 变体位 10xx（RFC 4122）
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
    )
}

// ─── UUIDv7 家族（WorkBuddy 对话链路的会话/消息/链路 id）──────
//
// 2026-10-16 对国际版桌面客户端 5.8.4 的抓包结论（参考实现
// workbuddy2api-hub #381，本仓与之对齐）：官方客户端的请求 / 消息 id 是
// 32 位无连字符 hex、会话 id 是带连字符的 UUID，都是 UUIDv7 家族
// （48 位毫秒时间戳打头，时间有序）。上游不校验版本位 —— 抓包里主对话的
// X-Conversation-ID 实际是 v4、辅助请求是 v7，两种都被正常接受 —— 所以
// 形态只求贴近，不承担语义。上游也不拿这些 id 存对话历史（同一 id 连发两轮、
// 第二轮只带 system+user，模型仍答不出上一轮），因此**每次请求现生成**，
// 不按会话维护映射；缺了整个头族才会触发渠道校验（400 / code 11-128，
// `conversation id missing`）。

/// 生成 16 字节的 UUIDv7（RFC 9562）：毫秒时间戳 + 版本位 7 + 变体位 10。
///
/// 随机源与 [`new_request_id`] 同款（`RandomState` 种子 + 进程内计数器），
/// 不为此引入新的随机依赖。
fn uuid7_bytes() -> [u8; 16] {
    use std::hash::{BuildHasher, Hasher};
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    let mix = |label: &[u8], salt: u64| -> u64 {
        let mut hasher = std::collections::hash_map::RandomState::new().build_hasher();
        hasher.write(label);
        hasher.write_u64(salt);
        hasher.finish()
    };
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let millis = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
        & ((1 << 48) - 1);
    let rand_a = mix(b"wb-uuid7-a", counter) & 0x0fff;
    let rand_b = mix(b"wb-uuid7-b", counter.wrapping_mul(0x9E37_79B9_7F4A_7C15)) & ((1 << 62) - 1);
    let int = ((millis as u128) << 80)
        | (0x7u128 << 76)
        | ((rand_a as u128) << 64)
        | (0b10u128 << 62)
        | (rand_b as u128);
    int.to_be_bytes()
}

/// 请求 / 消息 id（`X-Request-ID` / `X-Conversation-Message-ID` /
/// `X-Conversation-Request-ID` / `X-Root-Request-ID`）：32 位无连字符 hex。
pub fn new_message_id() -> String {
    let bytes = uuid7_bytes();
    let mut id = String::with_capacity(32);
    for byte in bytes {
        id.push_str(&format!("{byte:02x}"));
    }
    id
}

/// 会话 id（`X-Conversation-ID`）：带连字符的 UUID 形态。
pub fn new_conversation_id() -> String {
    let bytes = uuid7_bytes();
    format!(
        "{:02x}{:02x}{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3], bytes[4], bytes[5], bytes[6], bytes[7],
        bytes[8], bytes[9], bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15],
    )
}

/// 链路追踪的 span id（`traceparent` / b3 / `X-B3-SpanId`）：16 位 hex。
pub fn new_span_id() -> String {
    let bytes = uuid7_bytes();
    let mut id = String::with_capacity(16);
    for byte in &bytes[..8] {
        id.push_str(&format!("{byte:02x}"));
    }
    id
}

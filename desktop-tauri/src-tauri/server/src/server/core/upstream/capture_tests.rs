use super::*;
use super::sse::FramePolicy;
use crate::server::core::debug_traffic::TrafficCapture;
use futures::StreamExt;

const ANTHROPIC: &str = concat!(
    "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_test\"}}\n\n",
    "data: {\"type\":\"content_block_delta\",\"delta\":{\"type\":\"text_delta\",\"text\":\"hello\"}}\n\n",
    "data: {\"type\":\"message_stop\"}\n\n"
);
const CHAT: &str = concat!(
    "data: {\"choices\":[{\"delta\":{\"content\":\"hello\"},\"finish_reason\":null}]}\n\n",
    "data: {\"choices\":[{\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n",
    "data: [DONE]\n\n"
);

/// 构造一个「已经到手」的上游响应（两条出网栈合流后的形态）。
///
/// 测试只关心协议解析，不关心 TLS 后端 —— 直接拼一个 `UpstreamBody`，
/// 跳过整条 HTTP 栈。
fn response(body: &'static str) -> request::UpstreamBody {
    let headers = axum::http::HeaderMap::from_iter([(
        axum::http::header::CONTENT_TYPE,
        axum::http::HeaderValue::from_static("text/event-stream"),
    )]);
    request::UpstreamBody::from_stream(
        axum::http::StatusCode::OK,
        headers,
        Box::pin(futures::stream::once(async move {
            Ok(bytes::Bytes::from_static(body.as_bytes()))
        })),
    )
}

fn telemetry() -> (Arc<usage::RequestTelemetry>, Arc<TrafficCapture>) {
    let capture = Arc::new(TrafficCapture::begin("capture-test"));
    let telemetry = Arc::new(usage::RequestTelemetry::new());
    telemetry.set_capture(capture.clone());
    (telemetry, capture)
}

async fn drain(mut stream: ForwardStream) -> String {
    let mut output = Vec::new();
    while let Some(frame) = stream.next().await {
        output.extend_from_slice(&frame.unwrap());
    }
    String::from_utf8(output).unwrap()
}

#[tokio::test]
async fn translated_responses_capture_only_original_anthropic_bytes() {
    for streaming in [false, true] {
        let (telemetry, capture) = telemetry();
        let translated = Box::pin(translate::AnthropicToChatStream::new(
            response(ANTHROPIC),
            "test-model",
            &telemetry,
        ));
        if streaming {
            let stream = ForwardStream::from_translated(
                translated,
                None,
                ConnectionGuard::new(Connections::new()),
                telemetry,
                FramePolicy::default(),
            );
            assert!(drain(stream).await.contains("hello"));
        } else {
            let result = aggregate::aggregate_frame_stream(translated, telemetry, FramePolicy::default())
                .await
                .unwrap();
            assert_eq!(result.body["choices"][0]["message"]["content"], "hello");
        }
        assert_eq!(capture.captured_body(), ANTHROPIC);
    }
}

#[tokio::test]
async fn direct_chat_responses_still_capture_original_bytes_once() {
    for streaming in [false, true] {
        let (telemetry, capture) = telemetry();
        if streaming {
            let stream = ForwardStream::new(
                response(CHAT),
                None,
                ConnectionGuard::new(Connections::new()),
                telemetry,
                FramePolicy::default(),
            );
            assert!(drain(stream).await.contains("hello"));
        } else {
            let result = aggregate::aggregate_sse_completion(response(CHAT), telemetry, FramePolicy::default())
                .await
                .unwrap();
            assert_eq!(result.body["choices"][0]["message"]["content"], "hello");
        }
        assert_eq!(capture.captured_body(), CHAT);
    }
}

// Copyright 2026 Wayne Hong (h-alice) <contact@halice.art>
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! Session recovery of the MCP client (`refactor-plan.md` B3): the upstream forgets our session
//! — it restarted, or expired the session — and the same [`McpClient`] keeps working.
//!
//! On rmcp 0.17 the first `404` for our session was permanent: every later call failed until the
//! agent restarted. rmcp 3.x's streamable-HTTP transport re-runs the `initialize` handshake once
//! and retries the request on the new session (`reinit_on_expired_session`, which
//! `mcp_client::transport_config` sets explicitly). These tests pin that, and what happens when
//! the recovery itself cannot succeed, over the real HTTP transport against
//! [`FakeMcpHttp`](crate::test_support::FakeMcpHttp), which issues a fresh session id per
//! `initialize` and answers `404` to any id it has forgotten — as the rmcp 0.17 datacenter-mcp
//! server does. Run them with `cargo test --lib mcp_session_recovery`.

use std::time::{Duration, Instant};

use crate::mcp_client::{McpHandle, ToolCallError, ToolFailureKind};
use crate::mcp_error_taint::{
    assert_clean, assert_log_correlates, connect_with, guarded, DATA_TOOLS, GENEROUS_TIMEOUT,
};
use crate::test_support::{FakeInitMode, FakeMcpHttp, FakeMcpMode, FakeMcpUrlShape};

/// rmcp 3.12's `StreamableHttpClientTransportConfig::session_recovery_timeout` default: the
/// longest a re-handshake may take before the request it would retry fails.
const RMCP_SESSION_RECOVERY_TIMEOUT: Duration = Duration::from_secs(5);

async fn call(handle: &McpHandle) -> Result<String, ToolCallError> {
    handle
        .call_tool_text("bill_revenue", serde_json::Map::new())
        .await
}

/// Every rendering of a failed call is free of the endpoint's secrets and transport vocabulary,
/// and the one log line about it exists and is clean too.
fn assert_error_clean(err: &ToolCallError, fake: &FakeMcpHttp, label: &str) {
    for (what, text) in [
        ("model_text", err.model_text("bill_revenue")),
        ("summary", err.summary().to_string()),
        ("{:?}", format!("{err:?}")),
    ] {
        assert_clean(&format!("{label}: {what}"), &text, fake);
    }
    assert_log_correlates(&[err.ref_id().as_str().to_string()], fake);
}

/// rmcp's own words ("Session expired (HTTP 404)", "re-initialized…") never reach the model.
fn assert_no_rmcp_words(err: &ToolCallError, label: &str) {
    let text = err.model_text("bill_revenue");
    for word in [
        "http",
        "session expired",
        "re-initialized",
        "rmcp",
        "streamable",
    ] {
        assert!(
            !text.to_ascii_lowercase().contains(word),
            "{label}: `{word}` in the model text: {text}"
        );
    }
}

/// Wait (bounded) until the fake holds no hung request open.
async fn until_no_hung_request(fake: &FakeMcpHttp, label: &str) {
    let started = Instant::now();
    while fake.hung_open() > 0 {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{label}: a hung request is still open on the server"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Wait (bounded) until the fake holds `n` hung requests open.
async fn until_hung_requests(fake: &FakeMcpHttp, n: usize, label: &str) {
    let started = Instant::now();
    while fake.hung_open() < n {
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "{label}: the call never reached the server"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// B3. The server forgets the session after the client connected (answers the old session id with
/// `404`); the next `call_tool_text` on the same handle succeeds, and the server saw a second
/// handshake. Disabling `reinit_on_expired_session` makes this fail (mutation T02-M1).
#[tokio::test]
async fn a_forgotten_session_is_re_established_and_the_next_call_succeeds() {
    guarded(async {
        let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, DATA_TOOLS).await;
        let client = connect_with(&fake, GENEROUS_TIMEOUT).await;
        let handle = client.handle();
        assert_eq!(call(&handle).await.expect("healthy"), "fake data");
        assert_eq!(fake.initializes(), 1);

        fake.forget_sessions();
        let text = call(&handle)
            .await
            .expect("the first call after the server forgot the session succeeds");
        assert_eq!(text, "fake data");
        assert_eq!(fake.initializes(), 2, "the client handshook again");
        assert_eq!(
            fake.tool_calls(),
            3,
            "the healthy call, the attempt answered 404, its retry"
        );

        // The new session sticks: no further handshake.
        call(&handle).await.expect("and the one after it");
        assert_eq!(fake.initializes(), 2);
    })
    .await
}

/// `tools/list` (`list_openrouter_tools`) recovers the same way.
#[tokio::test]
async fn tools_list_recovers_after_a_forgotten_session_too() {
    guarded(async {
        let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, DATA_TOOLS).await;
        let client = connect_with(&fake, GENEROUS_TIMEOUT).await;
        let handle = client.handle();
        fake.forget_sessions();
        let tools = handle
            .list_openrouter_tools()
            .await
            .expect("tools/list after the server forgot the session");
        assert_eq!(tools.len(), DATA_TOOLS.len());
        assert_eq!(fake.initializes(), 2);
    })
    .await
}

/// The server goes away (every connect refused) and comes back on the same port with no memory
/// of the session — a restart with downtime. While it is down a call fails as `Unreachable`;
/// once it is back the next call re-establishes the session and succeeds.
#[tokio::test]
async fn a_server_that_went_away_and_came_back_on_the_same_port_is_used_again() {
    guarded(async {
        let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, DATA_TOOLS).await;
        let client = connect_with(&fake, GENEROUS_TIMEOUT).await;
        let handle = client.handle();
        call(&handle).await.expect("healthy");

        fake.shut_down().await;
        let down = call(&handle).await.expect_err("the server is down");
        assert_eq!(down.kind(), ToolFailureKind::Unreachable);
        assert_error_clean(&down, &fake, "server down");

        fake.listen_again().await;
        assert_eq!(
            call(&handle).await.expect("the server is back"),
            "fake data"
        );
        assert_eq!(fake.initializes(), 2);
    })
    .await
}

/// The server restarts while a call is in flight: the connection carrying the call is dropped and
/// the session forgotten. Pinned as observed on rmcp 3.12; the in-flight call is never replayed
/// (the server may have run it) and fails promptly, by the shape of what the server had sent:
/// - nothing yet (the POST was cut before any response header): `Unclassified`;
/// - SSE headers and no event (`HangAfterSseHeaders`): `Unreachable` — rmcp cannot resume a stream
///   without an event id and reports it as a closed transport;
/// - SSE headers and the priming event (`HangAfterPriming`, what the rmcp 0.17 datacenter-mcp
///   sends): `SessionLost` — rmcp waits the event's `retry`, resumes the stream with a `GET`
///   carrying `Last-Event-ID`, gets `404` for the forgotten session, and answers the call with its
///   own JSON-RPC error "Session expired (HTTP 404)", which `classify` recognises
///   (`is_rmcp_session_notice`); none of that text reaches the model.
///
/// The next call re-establishes the session and succeeds.
#[tokio::test]
async fn a_restart_during_a_call_fails_that_call_and_the_next_call_succeeds() {
    guarded(async {
        for (stall, expected) in [
            (FakeMcpMode::Hang, ToolFailureKind::Unclassified),
            (
                FakeMcpMode::HangAfterSseHeaders,
                ToolFailureKind::Unreachable,
            ),
            (
                FakeMcpMode::HangAfterPriming { retry_ms: 200 },
                ToolFailureKind::SessionLost,
            ),
        ] {
            let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, DATA_TOOLS).await;
            let client = connect_with(&fake, GENEROUS_TIMEOUT).await;
            let handle = client.handle();
            call(&handle).await.expect("healthy");

            fake.set_mode(stall.clone());
            let in_flight = tokio::spawn({
                let handle = handle.clone();
                async move { call(&handle).await }
            });
            until_hung_requests(&fake, 1, &format!("{stall:?}")).await;
            fake.set_mode(FakeMcpMode::Healthy);
            let started = Instant::now();
            fake.restart().await;

            let err = in_flight
                .await
                .expect("the call task")
                .expect_err("the call the restart cut off fails");
            assert_eq!(err.kind(), expected, "{stall:?}");
            assert!(
                started.elapsed() < GENEROUS_TIMEOUT / 2,
                "{stall:?}: it failed promptly, not at the call timeout"
            );
            assert_error_clean(&err, &fake, &format!("{stall:?}: in flight"));
            assert_no_rmcp_words(&err, &format!("{stall:?}: in flight"));
            if expected == ToolFailureKind::SessionLost {
                assert!(fake.gets() >= 1, "rmcp resumed the stream with a GET");
            }

            assert_eq!(
                call(&handle).await.expect("the next call succeeds"),
                "fake data",
                "{stall:?}"
            );
            assert_eq!(fake.initializes(), 2, "{stall:?}");
        }
    })
    .await
}

/// The server forgot the session and its re-handshake never answers: the call fails as
/// `SessionLost` once rmcp's recovery timeout (5 s) runs out — before our call timeout — and the
/// hung `initialize` is ended client-side. When the server answers handshakes again, the next call
/// recovers.
#[tokio::test]
async fn a_re_handshake_that_never_answers_fails_as_session_lost() {
    guarded(async {
        let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, DATA_TOOLS).await;
        let client = connect_with(&fake, GENEROUS_TIMEOUT).await;
        let handle = client.handle();
        call(&handle).await.expect("healthy");

        fake.forget_sessions();
        fake.set_init_mode(FakeInitMode::Hang);
        let started = Instant::now();
        let err = call(&handle)
            .await
            .expect_err("the session cannot be re-established");
        let elapsed = started.elapsed();
        assert_eq!(err.kind(), ToolFailureKind::SessionLost);
        assert!(
            elapsed >= RMCP_SESSION_RECOVERY_TIMEOUT && elapsed < GENEROUS_TIMEOUT,
            "ended by rmcp's recovery timeout, not ours: {elapsed:?}"
        );
        assert_error_clean(&err, &fake, "re-handshake hangs");
        until_no_hung_request(&fake, "the hung initialize").await;

        fake.set_init_mode(FakeInitMode::Healthy);
        assert_eq!(call(&handle).await.expect("recovered"), "fake data");
        assert_eq!(fake.initializes(), 3, "first, hung, recovered");
    })
    .await
}

/// The server forgot the session and its re-handshake fails with `500`: the call fails with that
/// failure (`ServerStatus { 500 }` — rmcp hands the recovery error to the request it would have
/// retried), not a generic one. When the server answers handshakes again, the next call recovers.
#[tokio::test]
async fn a_re_handshake_that_fails_reports_its_status_and_a_later_call_recovers() {
    guarded(async {
        let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, DATA_TOOLS).await;
        let client = connect_with(&fake, GENEROUS_TIMEOUT).await;
        let handle = client.handle();
        call(&handle).await.expect("healthy");

        fake.forget_sessions();
        fake.set_init_mode(FakeInitMode::Http500);
        let err = call(&handle)
            .await
            .expect_err("the session cannot be re-established");
        assert_eq!(err.kind(), ToolFailureKind::ServerStatus { status: 500 });
        assert_error_clean(&err, &fake, "re-handshake fails");

        fake.set_init_mode(FakeInitMode::Healthy);
        assert_eq!(call(&handle).await.expect("recovered"), "fake data");
        assert_eq!(fake.initializes(), 3, "first, failed, recovered");
    })
    .await
}

/// rmcp's second synthesised notice. A call is in flight on an SSE stream (the priming event
/// sent, the answer not yet) when the server forgets the session without cutting that connection;
/// a second call gets `404`, and rmcp re-runs the handshake. The re-handshake aborts every stream
/// of the old session, and the first call is answered with rmcp's own JSON-RPC error
/// "streamable HTTP session was re-initialized before the response arrived" — `SessionLost`, with
/// none of those words in the model text. The second call is retried on the new session and
/// succeeds, and so does the next one.
#[tokio::test]
async fn a_call_streaming_when_another_call_re_establishes_the_session_fails_as_session_lost() {
    guarded(async {
        let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, DATA_TOOLS).await;
        let client = connect_with(&fake, GENEROUS_TIMEOUT).await;
        let handle = client.handle();
        call(&handle).await.expect("healthy");

        fake.set_mode(FakeMcpMode::HangAfterPriming { retry_ms: 3000 });
        let streaming = tokio::spawn({
            let handle = handle.clone();
            async move { call(&handle).await }
        });
        until_hung_requests(&fake, 1, "the streaming call").await;
        fake.set_mode(FakeMcpMode::Healthy);
        fake.forget_sessions();

        let started = Instant::now();
        let second = call(&handle).await;
        assert_eq!(
            second.expect("the call that found the session gone is retried"),
            "fake data"
        );
        let err = streaming
            .await
            .expect("the call task")
            .expect_err("the call streaming on the old session fails");
        assert_eq!(err.kind(), ToolFailureKind::SessionLost);
        assert!(
            started.elapsed() < GENEROUS_TIMEOUT / 2,
            "it failed at the re-handshake, not at the call timeout"
        );
        assert_error_clean(&err, &fake, "streaming during a re-handshake");
        assert_no_rmcp_words(&err, "streaming during a re-handshake");
        until_no_hung_request(&fake, "the old session's stream").await;

        assert_eq!(call(&handle).await.expect("and the next"), "fake data");
        assert_eq!(fake.initializes(), 2);
    })
    .await
}

/// A healthy but slow call is in flight (a JSON-mode answer still being computed) when another
/// call finds the session gone. rmcp lets old-session POSTs finish for up to its recovery timeout
/// (5 s) before it re-runs the handshake; the slow call, still unanswered then, is ended and
/// fails as `SessionLost`, and the call that found the session gone waits those 5 s plus the
/// handshake, then is retried and succeeds. Pinned as observed on rmcp 3.12.1.
#[tokio::test]
async fn a_slow_call_on_the_old_session_fails_as_session_lost_when_another_call_re_establishes_it()
{
    guarded(async {
        let fake = FakeMcpHttp::start(FakeMcpUrlShape::Plain, DATA_TOOLS).await;
        let client = connect_with(&fake, GENEROUS_TIMEOUT).await;
        let handle = client.handle();
        call(&handle).await.expect("healthy");

        fake.set_mode(FakeMcpMode::SlowJson(Duration::from_secs(8)));
        let started = Instant::now();
        let slow = tokio::spawn({
            let handle = handle.clone();
            async move {
                let result = call(&handle).await;
                (result, Instant::now())
            }
        });
        while fake.tool_calls() < 2 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        fake.set_mode(FakeMcpMode::Healthy);
        fake.forget_sessions();

        let other = call(&handle).await;
        let other_done = started.elapsed();
        assert_eq!(other.expect("retried on the new session"), "fake data");
        let (slow, slow_done) = slow.await.expect("the slow call task");
        let err = slow.expect_err("the slow call on the old session is ended");
        assert_eq!(err.kind(), ToolFailureKind::SessionLost);
        let slow_done = slow_done - started;
        assert!(
            slow_done >= RMCP_SESSION_RECOVERY_TIMEOUT && slow_done < Duration::from_secs(8),
            "ended at rmcp's recovery timeout, before its answer was due: {slow_done:?}"
        );
        assert!(
            other_done >= RMCP_SESSION_RECOVERY_TIMEOUT,
            "the other call waited for the old session's POSTs: {other_done:?}"
        );
        assert_error_clean(&err, &fake, "slow call during recovery");
        assert_eq!(fake.initializes(), 2);
    })
    .await
}

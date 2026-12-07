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

//! `McpFleet` tests. Deadline arithmetic runs over in-memory stubs on a paused clock (no socket
//! is involved, so virtual time is exact); everything observable only on the wire (session
//! `DELETE`s, `Authorization` headers, redirects) runs over [`FakeMcpHttp`] on a real clock with
//! short real deadlines. Every test is `guarded`, so a missing deadline fails instead of hanging.
//!
//! Start failures are covered at both stages over the wire: a failed handshake and a failed
//! `tools/list` (each answered with server text echoing the path, `?token=` query and
//! `Authorization` header) log one line under the error's ref that carries none of it.

use std::time::Duration;

use super::*;
use crate::mcp_error_taint::{captured_log, guarded, line_target, timeout_config};
use crate::mcp_topology::ServerSpec;
use crate::test_support::{
    in_memory_client, install_tracing_capture, FakeInitMode, FakeMcpHttp, FakeMcpMode,
    FakeMcpUrlShape, FakeRedirectTarget, StubListing,
};

/// The deadline of the in-memory tests (virtual time).
const DEADLINE: Duration = Duration::from_secs(10);

/// One in-memory server: name, tools, `tools/list` behaviour, instructions.
type Stub = (
    &'static str,
    &'static [&'static str],
    StubListing,
    Option<&'static str>,
);

fn entries(names: &[&str]) -> Vec<(ServerName, Option<BearerToken>)> {
    names
        .iter()
        .map(|name| (ServerName::parse(name).expect("valid name"), None))
        .collect()
}

/// Start a fleet over in-memory stubs with [`DEADLINE`].
async fn start_in_memory(stubs: &[Stub]) -> Result<McpFleet, FleetError> {
    let config = timeout_config(DEADLINE);
    let names: Vec<&str> = stubs.iter().map(|stub| stub.0).collect();
    McpFleet::start_with(entries(&names), DEADLINE, |i| {
        let (_, tools, listing, instructions) = stubs[i];
        in_memory_client(tools, listing, instructions, &config)
    })
    .await
}

fn pending_names(err: &FleetError) -> Vec<&str> {
    match err {
        FleetError::NotReady { servers, deadline } => {
            assert_eq!(*deadline, DEADLINE);
            servers.iter().map(ServerName::as_str).collect()
        }
        other => panic!("expected NotReady, got {other}"),
    }
}

/// Elapsed virtual time is the deadline (tokio rounds timers up to the next millisecond).
fn assert_one_deadline(elapsed: Duration) {
    assert!(
        elapsed >= DEADLINE && elapsed <= DEADLINE + Duration::from_millis(5),
        "{elapsed:?} is not one deadline"
    );
}

#[tokio::test(start_paused = true)]
async fn two_servers_start_with_their_own_tools_and_instructions() {
    guarded(async {
        let fleet = start_in_memory(&[
            (
                "alpha",
                &["a_one", "a_two"],
                StubListing::Answer,
                Some("alpha rules"),
            ),
            ("beta", &["b_one"], StubListing::Answer, None),
        ])
        .await
        .expect("both start");
        let servers = fleet.servers();
        let summary: Vec<(&str, Vec<String>, Option<String>)> = servers
            .iter()
            .map(|server| {
                (
                    server.name().as_str(),
                    server
                        .tools()
                        .iter()
                        .map(|tool| tool.name.clone())
                        .collect(),
                    server.instructions().map(str::to_string),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                (
                    "alpha",
                    vec!["a_one".to_string(), "a_two".to_string()],
                    Some("alpha rules".to_string())
                ),
                ("beta", vec!["b_one".to_string()], None),
            ]
        );
        fleet.shutdown().await;
    })
    .await;
}

/// D8: a server whose `tools/list` never answers fails start at the deadline, naming only it.
/// Without the deadline the start never returns and `guarded` fails the test.
#[tokio::test(start_paused = true)]
async fn a_tools_list_that_never_answers_fails_start_at_the_deadline() {
    guarded(async {
        let started = tokio::time::Instant::now();
        let err = start_in_memory(&[
            ("alpha", &["a_one"], StubListing::Answer, None),
            ("beta", &["b_one"], StubListing::Never, None),
        ])
        .await
        .err()
        .expect("beta never lists");
        assert_one_deadline(started.elapsed());
        assert_eq!(pending_names(&err), ["beta"]);
        assert!(err.to_string().contains("`beta`"), "{err}");
        assert!(!err.to_string().contains("alpha"), "{err}");
    })
    .await;
}

/// X6: two hung servers fail start after ONE deadline, both named.
#[tokio::test(start_paused = true)]
async fn two_hung_servers_fail_start_after_one_deadline_not_two() {
    guarded(async {
        let started = tokio::time::Instant::now();
        let err = start_in_memory(&[
            ("alpha", &["a_one"], StubListing::Never, None),
            ("beta", &["b_one"], StubListing::Never, None),
        ])
        .await
        .err()
        .expect("neither lists");
        assert_one_deadline(started.elapsed());
        assert_eq!(pending_names(&err), ["alpha", "beta"]);
    })
    .await;
}

/// X6, the concurrency itself: two servers that each need 60 % of the deadline both make it —
/// one after the other they would need 120 % and fail.
#[tokio::test(start_paused = true)]
async fn servers_start_concurrently_so_two_slow_ones_fit_one_deadline() {
    guarded(async {
        let slow = StubListing::After(DEADLINE * 6 / 10);
        let started = tokio::time::Instant::now();
        let fleet = start_in_memory(&[
            ("alpha", &["a_one"], slow, None),
            ("beta", &["b_one"], slow, None),
        ])
        .await
        .expect("both fit one deadline when concurrent");
        assert!(started.elapsed() < DEADLINE, "{:?}", started.elapsed());
        assert_eq!(fleet.servers().len(), 2);
        fleet.shutdown().await;
    })
    .await;
}

// ──── over real loopback HTTP ────

fn spec(name: &str, fake: &FakeMcpHttp, with_token: bool) -> ServerSpec {
    ServerSpec::for_tests(
        name,
        &fake.url,
        with_token.then_some(fake.bearer_marker.as_str()),
    )
}

async fn start_http(specs: Vec<ServerSpec>, deadline: Duration) -> Result<McpFleet, FleetError> {
    install_tracing_capture();
    McpFleet::start(&Topology::for_tests(specs), &timeout_config(deadline)).await
}

/// Neither marker of `fake` (URL path, URL token, bearer token), nor any URL, is in `text`.
fn assert_no_secret(label: &str, text: &str, fake: &FakeMcpHttp) {
    for needle in [
        fake.path_marker.as_str(),
        fake.token_marker.as_str(),
        fake.bearer_marker.as_str(),
        "http://",
        "127.0.0.1",
    ] {
        assert!(!text.contains(needle), "{label} leaks `{needle}`:\n{text}");
    }
}

/// Partial failure: the first server's session opened; the second fails its handshake; start
/// fails naming only the second, after closing the first (its session `DELETE` reached it).
#[tokio::test]
async fn a_failed_handshake_closes_the_sessions_that_opened_and_names_only_its_server() {
    guarded(async {
        let alpha = FakeMcpHttp::start(FakeMcpUrlShape::Plain, &["a_one"]).await;
        let beta = FakeMcpHttp::start(FakeMcpUrlShape::Plain, &["b_one"]).await;
        beta.set_init_mode(FakeInitMode::DelayedHttp500(Duration::from_millis(300)));
        let err = start_http(
            vec![spec("alpha", &alpha, true), spec("beta", &beta, true)],
            Duration::from_secs(5),
        )
        .await
        .err()
        .expect("beta fails");
        let FleetError::Failed {
            server,
            stage,
            ref_id,
        } = &err
        else {
            panic!("expected Failed, got {err}");
        };
        assert_eq!((server.as_str(), *stage), ("beta", FleetStage::Connect));
        assert_eq!(alpha.deletes(), 1, "alpha's session must be closed");
        let text = format!("{err} {err:?}");
        assert!(!text.contains("alpha"), "{text}");
        for fake in [&alpha, &beta] {
            assert_no_secret("the error", &text, fake);
        }
        let log = captured_log();
        let line = log
            .lines()
            .find(|line| line.contains(ref_id.as_str()))
            .expect("the failure is logged under its ref");
        assert!(line.contains("server=beta"), "{line}");
        for fake in [&alpha, &beta] {
            assert_no_secret("the failure log line", line, fake);
        }
    })
    .await;
}

/// A server that hangs on close cannot hang boot: its close is given up at the call timeout
/// (rmcp's own bound is 5 s, so without ours this takes over 5 s).
#[tokio::test]
async fn closing_after_a_failure_is_bounded_when_a_server_hangs_on_close() {
    guarded(async {
        let deadline = Duration::from_millis(600);
        let alpha = FakeMcpHttp::start(FakeMcpUrlShape::Plain, &["a_one"]).await;
        alpha.set_stall_deletes(true);
        let beta = FakeMcpHttp::start(FakeMcpUrlShape::Plain, &["b_one"]).await;
        beta.set_init_mode(FakeInitMode::DelayedHttp500(Duration::from_millis(200)));
        let started = std::time::Instant::now();
        let err = start_http(
            vec![spec("alpha", &alpha, false), spec("beta", &beta, false)],
            deadline,
        )
        .await
        .err()
        .expect("beta fails");
        let elapsed = started.elapsed();
        assert!(matches!(err, FleetError::Failed { .. }), "{err}");
        assert_eq!(alpha.deletes(), 1);
        assert!(elapsed < Duration::from_secs(3), "{elapsed:?}");
    })
    .await;
}

/// `shutdown` closes every server concurrently, each bounded: two servers hanging on close
/// take about one bound, not two, and not rmcp's 5 s.
#[tokio::test]
async fn shutdown_closes_every_server_concurrently_each_bounded() {
    guarded(async {
        let deadline = Duration::from_millis(1500);
        let alpha = FakeMcpHttp::start(FakeMcpUrlShape::Plain, &["a_one"]).await;
        let beta = FakeMcpHttp::start(FakeMcpUrlShape::Plain, &["b_one"]).await;
        let fleet = start_http(
            vec![spec("alpha", &alpha, false), spec("beta", &beta, false)],
            deadline,
        )
        .await
        .expect("both start");
        alpha.set_stall_deletes(true);
        beta.set_stall_deletes(true);
        let started = std::time::Instant::now();
        fleet.shutdown().await;
        let elapsed = started.elapsed();
        assert_eq!((alpha.deletes(), beta.deletes()), (1, 1));
        assert!(
            elapsed >= deadline && elapsed < deadline * 2 - Duration::from_millis(300),
            "{elapsed:?}"
        );
    })
    .await;
}

/// The token goes to its own server on every request; a server without `token_env` receives no
/// `Authorization` header at all.
#[tokio::test]
async fn the_token_goes_to_its_own_server_only() {
    guarded(async {
        let alpha = FakeMcpHttp::start(FakeMcpUrlShape::Plain, &["a_one"]).await;
        let beta = FakeMcpHttp::start(FakeMcpUrlShape::Plain, &["b_one"]).await;
        let fleet = start_http(
            vec![spec("alpha", &alpha, true), spec("beta", &beta, false)],
            Duration::from_secs(5),
        )
        .await
        .expect("both start");
        for (server, tool) in fleet.servers().iter().zip(["a_one", "b_one"]) {
            server
                .handle()
                .call_tool_text(tool, Default::default())
                .await
                .expect("the call succeeds");
        }
        fleet.shutdown().await;

        let expected = format!("bearer {}", alpha.bearer_marker);
        let alpha_seen = alpha.authorizations();
        assert!(alpha_seen.iter().any(|(method, _)| method == "delete"));
        assert!(alpha_seen.len() >= 4, "{alpha_seen:?}");
        for (method, authorization) in &alpha_seen {
            assert_eq!(
                authorization.as_deref(),
                Some(expected.as_str()),
                "{method}"
            );
        }
        let beta_seen = beta.authorizations();
        assert!(beta_seen.len() >= 4, "{beta_seen:?}");
        for (method, authorization) in &beta_seen {
            assert_eq!(authorization, &None, "{method}");
        }
        assert!(!format!("{beta_seen:?}").contains(&alpha.bearer_marker));
    })
    .await;
}

/// A cross-origin redirect is not followed, so the token never reaches another origin; a
/// same-origin one is followed with it (the control: the target does record the header).
#[tokio::test]
async fn a_cross_origin_redirect_does_not_carry_the_token() {
    guarded(async {
        let alpha = FakeMcpHttp::start(FakeMcpUrlShape::Plain, &["a_one"]).await;
        let fleet = start_http(vec![spec("alpha", &alpha, true)], Duration::from_secs(5))
            .await
            .expect("starts");
        let handle = fleet.servers()[0].handle();

        alpha.set_mode(FakeMcpMode::Redirect {
            status: 307,
            target: FakeRedirectTarget::CrossOrigin,
        });
        let _ = handle.call_tool_text("a_one", Default::default()).await;
        let moved = alpha.moved_requests();
        assert!(
            moved.is_empty(),
            "a cross-origin redirect was followed: {moved:?}"
        );

        alpha.set_mode(FakeMcpMode::Redirect {
            status: 307,
            target: FakeRedirectTarget::SameOrigin,
        });
        handle
            .call_tool_text("a_one", Default::default())
            .await
            .expect("a same-origin 307 is followed");
        let expected = format!("bearer {}", alpha.bearer_marker);
        let moved = alpha.moved_requests();
        assert_eq!(moved.len(), 1, "{moved:?}");
        assert_eq!(moved[0].authorization.as_deref(), Some(expected.as_str()));
        fleet.shutdown().await;
    })
    .await;
}

/// The token marker is in no log line, no error and no `Debug` output, on success, on a failed
/// handshake, and on a failed `tools/list`.
#[tokio::test]
async fn the_token_is_in_no_log_line_error_or_debug_output() {
    guarded(async {
        let alpha = FakeMcpHttp::start(FakeMcpUrlShape::Plain, &["a_one"]).await;
        let specs = vec![spec("alpha", &alpha, true)];
        let topology = Topology::for_tests(specs.clone());
        let mut texts = vec![format!("{topology:?}"), format!("{:?}", specs[0].token())];

        let fleet = start_http(specs.clone(), Duration::from_secs(5))
            .await
            .expect("starts");
        fleet.shutdown().await;

        alpha.set_init_mode(FakeInitMode::Http500);
        let err = start_http(specs.clone(), Duration::from_secs(5))
            .await
            .err()
            .expect("the handshake fails");
        texts.push(format!("{err} {err:?}"));

        alpha.set_init_mode(FakeInitMode::Healthy);
        alpha.set_stall_tools_list(true);
        let err = start_http(specs, Duration::from_millis(400))
            .await
            .err()
            .expect("tools/list stalls");
        texts.push(format!("{err} {err:?}"));

        texts.push(captured_log());
        for text in &texts {
            assert!(
                !text.contains(&alpha.bearer_marker),
                "the token leaks into:\n{text}"
            );
        }
    })
    .await;
}

/// This crate's one log line under `ref_id` carries none of `fake`'s secrets (path marker,
/// `?token=` marker, bearer token — the fake's token is unreserved, so its percent-encoded form
/// is the same text) and no rmcp or reqwest type text; no line of this crate carries the secrets.
/// rmcp's own TRACE lines are in the capture too and are not ours to assert on.
fn assert_clean_failure_log(ref_id: &ErrorRef, fake: &FakeMcpHttp) {
    let log = captured_log();
    let ours: Vec<&str> = log
        .lines()
        .filter(|line| line_target(line).is_some_and(|t| t.starts_with("datacenter_agent")))
        .collect();
    let under_ref: Vec<&&str> = ours
        .iter()
        .filter(|line| line.contains(ref_id.as_str()))
        .collect();
    assert_eq!(under_ref.len(), 1, "one line under the ref: {under_ref:#?}");
    let line = under_ref[0];
    assert!(line.contains("MCP server failed to start"), "{line}");
    for needle in ["rmcp::", "reqwest", "bad request", "authorization"] {
        assert!(
            !line.to_ascii_lowercase().contains(needle),
            "`{needle}` in: {line}"
        );
    }
    for line in &ours {
        for needle in [
            fake.path_marker.as_str(),
            fake.token_marker.as_str(),
            fake.bearer_marker.as_str(),
        ] {
            assert!(!line.contains(needle), "`{needle}` in: {line}");
        }
    }
}

/// T05 close-out A(1): `tools/list` at start answered `400 text/plain` echoing the request line
/// and the `Authorization` header fails start at `ListTools`, and the failure's log line holds
/// none of that text.
#[tokio::test]
async fn a_failed_tools_list_echoing_secrets_logs_none_of_them() {
    guarded(async {
        let alpha = FakeMcpHttp::start(FakeMcpUrlShape::Plain, &["a_one"]).await;
        alpha.set_echo_tools_list(true);
        let err = start_http(vec![spec("alpha", &alpha, true)], Duration::from_secs(5))
            .await
            .err()
            .expect("tools/list fails");
        let FleetError::Failed {
            server,
            stage,
            ref_id,
        } = &err
        else {
            panic!("expected Failed, got {err}");
        };
        assert_eq!((server.as_str(), *stage), ("alpha", FleetStage::ListTools));
        assert_no_secret("the error", &format!("{err} {err:?}"), &alpha);
        assert_clean_failure_log(ref_id, &alpha);
        assert_eq!(alpha.deletes(), 1, "the opened session is closed");
    })
    .await;
}

/// T05 close-out A(2): `server/discover` and `initialize` answered `200 application/json` with a
/// body that is not JSON-RPC and echoes every secret fail start at `Connect`, and the failure's
/// log line holds none of it.
#[tokio::test]
async fn a_failed_handshake_echoing_secrets_logs_none_of_them() {
    guarded(async {
        let alpha = FakeMcpHttp::start(FakeMcpUrlShape::Plain, &["a_one"]).await;
        alpha.set_init_mode(FakeInitMode::EchoJson);
        let err = start_http(vec![spec("alpha", &alpha, true)], Duration::from_secs(5))
            .await
            .err()
            .expect("the handshake fails");
        let FleetError::Failed {
            server,
            stage,
            ref_id,
        } = &err
        else {
            panic!("expected Failed, got {err}");
        };
        assert_eq!((server.as_str(), *stage), ("alpha", FleetStage::Connect));
        assert_no_secret("the error", &format!("{err} {err:?}"), &alpha);
        assert_clean_failure_log(ref_id, &alpha);
    })
    .await;
}

/// T05 close-out D: a session whose `tools/list` is still in flight at the deadline is closed —
/// after `NotReady` the server has seen its `DELETE`.
#[tokio::test]
async fn a_session_listing_at_the_deadline_is_closed() {
    guarded(async {
        let alpha = FakeMcpHttp::start(FakeMcpUrlShape::Plain, &["a_one"]).await;
        alpha.set_stall_tools_list(true);
        let err = start_http(vec![spec("alpha", &alpha, false)], Duration::from_millis(400))
            .await
            .err()
            .expect("tools/list stalls");
        assert!(
            matches!(&err, FleetError::NotReady { servers, .. } if servers.len() == 1 && servers[0].as_str() == "alpha"),
            "{err}"
        );
        assert_eq!(alpha.deletes(), 1, "the listing session must be closed");
    })
    .await;
}

/// T05 close-out D: a handshake that never answers ends at the one fleet deadline, naming that
/// server only (the healthy one beside it is closed).
#[tokio::test]
async fn a_hung_handshake_is_not_ready_at_the_deadline() {
    guarded(async {
        let deadline = Duration::from_millis(500);
        let alpha = FakeMcpHttp::start(FakeMcpUrlShape::Plain, &["a_one"]).await;
        let beta = FakeMcpHttp::start(FakeMcpUrlShape::Plain, &["b_one"]).await;
        beta.set_init_mode(FakeInitMode::Hang);
        let started = std::time::Instant::now();
        let err = start_http(
            vec![spec("alpha", &alpha, false), spec("beta", &beta, false)],
            deadline,
        )
        .await
        .err()
        .expect("beta never answers");
        let elapsed = started.elapsed();
        let FleetError::NotReady {
            servers,
            deadline: reported,
        } = &err
        else {
            panic!("expected NotReady, got {err}");
        };
        let names: Vec<&str> = servers.iter().map(ServerName::as_str).collect();
        assert_eq!(names, ["beta"]);
        assert_eq!(*reported, deadline);
        assert!(
            elapsed >= deadline && elapsed < deadline * 3,
            "{elapsed:?} is not about one deadline"
        );
        assert_eq!(alpha.deletes(), 1, "alpha's session is closed");
    })
    .await;
}

/// The second redaction layer: the server's token, raw and percent-encoded, becomes
/// `[redacted-token]`; without a token the detail is unchanged.
#[test]
fn failure_detail_replaces_the_token_raw_and_percent_encoded() {
    let token = BearerToken::for_tests("s3cr et/+t0k");
    let detail = "saw s3cr et/+t0k and s3cr%20et%2F%2Bt0k here";
    assert_eq!(
        failure_detail(detail, Some(&token)),
        "saw [redacted-token] and [redacted-token] here"
    );
    assert_eq!(failure_detail(detail, None), detail);
}

// ──── T06 close-out H ────

/// The start deadline is ONE deadline from the start, not restarted after each server finishes:
/// alpha lists at 60 % of it, beta never does, and start fails at exactly the deadline (a timer
/// restarted after alpha would end it at 160 %).
#[tokio::test(start_paused = true)]
async fn the_start_deadline_is_not_restarted_when_a_server_finishes() {
    guarded(async {
        let started = tokio::time::Instant::now();
        let err = start_in_memory(&[
            (
                "alpha",
                &["a_one"],
                StubListing::After(DEADLINE * 6 / 10),
                None,
            ),
            ("beta", &["b_one"], StubListing::Never, None),
        ])
        .await
        .err()
        .expect("beta never lists");
        assert_one_deadline(started.elapsed());
        assert_eq!(pending_names(&err), ["beta"]);
    })
    .await;
}

/// The (by-design logged) JSON-RPC message of a failed start: a newline, a `key="forged"` pair
/// and a URL with userinfo come out as ONE escaped line under the error's ref, the URL redacted.
#[tokio::test(start_paused = true)]
async fn a_start_failure_message_is_logged_as_one_escaped_line_with_urls_redacted() {
    const MESSAGE: &str =
        "H1-START-FAILURE bad\nkey=\"H1forged\" see https://user:pass@host.example/x";
    guarded(async {
        install_tracing_capture();
        let err = start_in_memory(&[
            ("alpha", &["a_one"], StubListing::Answer, None),
            ("beta", &["b_one"], StubListing::Error(MESSAGE), None),
        ])
        .await
        .err()
        .expect("beta fails its listing");
        let FleetError::Failed { ref_id, .. } = &err else {
            panic!("expected Failed, got {err}");
        };
        let log = captured_log();
        let lines: Vec<&str> = log
            .lines()
            .filter(|line| {
                line.contains(ref_id.as_str())
                    || line.contains("H1-START")
                    || line.contains("H1forged")
            })
            // rmcp's own lines are off in production (`logging`).
            .filter(|line| !line.contains("rmcp::"))
            .collect();
        assert_eq!(lines.len(), 1, "{lines:#?}");
        let line = lines[0];
        assert!(line.contains("MCP server failed to start"), "{line}");
        assert!(line.contains("H1-START-FAILURE bad\\u{a}key="), "{line}");
        for secret in ["user:pass", "host.example"] {
            assert!(!line.contains(secret), "{secret}: {line}");
        }
    })
    .await;
}

/// A failed close is logged as one escaped line, URLs redacted.
#[test]
fn a_close_failure_is_logged_as_one_escaped_line_with_urls_redacted() {
    install_tracing_capture();
    let err =
        anyhow::anyhow!("H2-CLOSE-FAILURE bad\nkey=\"H2forged\" https://user:pass@host.example/y")
            .context("cancelling the MCP service");
    log_close_failure(&ServerName::parse("alpha").expect("valid name"), &err);
    let log = captured_log();
    let lines: Vec<&str> = log
        .lines()
        .filter(|line| line.contains("H2-CLOSE-FAILURE") || line.contains("H2forged"))
        .collect();
    assert_eq!(lines.len(), 1, "{lines:#?}");
    assert!(
        lines[0].contains("MCP session close failed"),
        "{}",
        lines[0]
    );
    assert!(lines[0].contains("bad\\u{a}key="), "{}", lines[0]);
    assert!(!lines[0].contains("user:pass"), "{}", lines[0]);
}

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

use std::collections::BTreeSet;
use std::sync::Arc;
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

/// Start an all-or-nothing fleet over in-memory stubs with [`DEADLINE`].
async fn start_in_memory(stubs: &[Stub]) -> Result<McpFleet, FleetError> {
    let config = timeout_config(DEADLINE);
    let names: Vec<&str> = stubs.iter().map(|stub| stub.0).collect();
    let stubs: Vec<Stub> = stubs.to_vec();
    let open_config = config.clone();
    let connect: Connect = Arc::new(move |i, probe| {
        let (_, tools, listing, instructions) = stubs[i];
        let config = open_config.clone();
        Box::pin(
            async move { in_memory_client(tools, listing, instructions, &config, probe).await },
        )
    });
    McpFleet::start_with(
        entries(&names),
        &config,
        StartMode::AllReady,
        BTreeSet::new(),
        connect,
        "test",
    )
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
async fn a_listing_over_the_tool_limit_is_rejected_and_a_smaller_list_recovers() {
    guarded(async {
        let names: Vec<String> = (0..1025).map(|i| format!("tool_{i}")).collect();
        let names: Vec<&str> = names.iter().map(String::as_str).collect();
        let alpha = StubControl::new(&names, StubListing::Answer, None);
        let config = policy(DEADLINE, Duration::from_secs(2), Duration::from_secs(3600));
        let fleet = start_controlled(&[("alpha", &alpha)], &config, StartMode::Degraded)
            .await
            .expect("degraded start");
        assert!(!is_ready(&fleet.catalog(), "alpha"));
        assert!(fleet.catalog().tool_names().is_empty());
        alpha.set_tools(&names[..1024]);
        let mut rx = fleet.subscribe();
        wait_for(&mut rx, |catalog| is_ready(catalog, "alpha")).await;
        assert_eq!(fleet.catalog().tool_names().len(), 1024);
        fleet.shutdown().await;
    })
    .await;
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
        let catalog = fleet.catalog();
        let summary: Vec<(&str, Vec<String>, Option<String>)> = catalog
            .servers()
            .map(|server| {
                (
                    server.name().as_str(),
                    server.tools().to_vec(),
                    server.conventions().map(str::to_string),
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                (
                    "alpha",
                    vec!["alpha__a_one".to_string(), "alpha__a_two".to_string()],
                    Some("alpha rules".to_string())
                ),
                ("beta", vec!["beta__b_one".to_string()], None),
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
        assert_eq!(
            fleet.catalog().servers().filter(|s| s.is_ready()).count(),
            2
        );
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
    McpFleet::start(
        &Topology::for_tests(specs),
        &timeout_config(deadline),
        StartMode::AllReady,
        BTreeSet::new(),
    )
    .await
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
        let catalog = fleet.catalog();
        for (name, tool) in [("alpha__a_one", "a_one"), ("beta__b_one", "b_one")] {
            let (handle, _) = catalog.route(name).expect("routed");
            handle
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
        let (handle, _) = fleet.catalog().route("alpha__a_one").expect("routed");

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

/// A failed close is logged as one escaped line, URLs redacted — driven through `close_all`, the
/// shutdown's own close loop (T07 close-out C), with a close that fails with a newline, a forged
/// `key="v"` field and a URL carrying credentials, host, path and a token query. Checked: logging
/// `{err:#}` raw in `log_close_failure` (or skipping it in `close_all`) fails this test.
#[tokio::test]
async fn a_close_failure_is_logged_as_one_escaped_line_with_urls_redacted() {
    install_tracing_capture();
    let sessions = vec![(ServerName::parse("alpha").expect("valid name"), ())];
    close_all(sessions, Duration::from_secs(1), |()| async {
        Err(anyhow::anyhow!(
            "H2-CLOSE-FAILURE bad\nkey=\"H2forged\" \
             https://user:pass@h2host.example/h2path?token=H2TOKEN"
        )
        .context("cancelling the MCP service"))
    })
    .await;
    let log = captured_log();
    let lines: Vec<&str> = log
        .lines()
        .filter(|line| line.contains("H2-CLOSE-FAILURE") || line.contains("H2forged"))
        .collect();
    assert_eq!(lines.len(), 1, "{lines:#?}");
    let line = lines[0];
    assert!(line.contains("MCP session close failed"), "{line}");
    assert!(line.contains("server=alpha"), "{line}");
    assert!(line.contains("bad\\u{a}key="), "{line}");
    assert!(
        !line.contains(" key=\"H2forged\""),
        "a forged field: {line}"
    );
    for secret in ["user:pass", "h2host.example", "h2path", "H2TOKEN"] {
        assert!(!line.contains(secret), "{secret}: {line}");
    }
}

// ──── the supervisor (T08) ────

use crate::test_support::StubControl;
use crate::tool_catalog::ToolCatalog;

/// An `[mcp]` policy: `deadline` (call timeout and start deadline), backoff cap, refresh interval.
fn policy(deadline: Duration, backoff_max: Duration, refresh: Duration) -> McpConfig {
    McpConfig {
        retry_backoff_max_ms: std::num::NonZeroU64::new(backoff_max.as_millis() as u64)
            .expect("non-zero"),
        refresh_interval_ms: std::num::NonZeroU64::new(refresh.as_millis() as u64)
            .expect("non-zero"),
        ..timeout_config(deadline)
    }
}

/// Start a fleet over in-memory stubs driven by `controls` (one per server, in name order).
async fn start_controlled(
    servers: &[(&str, &StubControl)],
    config: &McpConfig,
    mode: StartMode,
) -> Result<McpFleet, FleetError> {
    McpFleet::start_over_stubs(servers, config, mode, BTreeSet::new()).await
}

/// Wait until the published catalog satisfies `ready` (the test's `guarded` bounds the wait).
async fn wait_for(rx: &mut CatalogReceiver, ready: impl Fn(&ToolCatalog) -> bool) {
    rx.wait_for(|catalog| ready(catalog))
        .await
        .expect("the fleet is alive");
}

fn is_ready(catalog: &ToolCatalog, server: &str) -> bool {
    catalog.server(server).is_some_and(|s| s.is_ready())
}

/// Degraded start: beta's `tools/list` never answers, so start returns at exactly the deadline
/// with alpha ready and beta unavailable (no error); beta is retried in the background, and once
/// it answers it becomes ready in a newly published snapshot — no restart. Under `AllReady` the
/// same setup is `NotReady` (`a_tools_list_that_never_answers_fails_start_at_the_deadline`).
#[tokio::test(start_paused = true)]
async fn degraded_start_serves_the_ready_server_at_the_deadline_and_recovers_the_other() {
    guarded(async {
        let alpha = StubControl::new(&["a_one"], StubListing::Answer, None);
        let beta = StubControl::new(&["b_one"], StubListing::Never, None);
        let config = policy(DEADLINE, Duration::from_secs(1), Duration::from_secs(3600));
        let started = tokio::time::Instant::now();
        let fleet = start_controlled(
            &[("alpha", &alpha), ("beta", &beta)],
            &config,
            StartMode::Degraded,
        )
        .await
        .expect("a degraded start never fails on upstream state");
        assert_one_deadline(started.elapsed());
        let catalog = fleet.catalog();
        assert!(is_ready(&catalog, "alpha"));
        assert!(!is_ready(&catalog, "beta"));
        assert_eq!(catalog.tool_names(), ["alpha__a_one"]);

        beta.set_listing(StubListing::Answer);
        let mut rx = fleet.subscribe();
        wait_for(&mut rx, |c| is_ready(c, "beta")).await;
        assert!(fleet.catalog().lookup("beta__b_one").is_some());
        assert!(beta.connects() >= 2, "beta was reconnected");
        fleet.shutdown().await;
    })
    .await;
}

/// A server whose connect fails at once does not hold a degraded start until the deadline: start
/// returns when every server's first attempt has ended.
#[tokio::test(start_paused = true)]
async fn a_degraded_start_returns_once_every_first_attempt_ended() {
    guarded(async {
        let alpha = StubControl::new(&["a_one"], StubListing::Answer, None);
        let beta = StubControl::new(&["b_one"], StubListing::Answer, None);
        beta.set_refuse_connect(true);
        let config = policy(DEADLINE, Duration::from_secs(1), Duration::from_secs(3600));
        let started = tokio::time::Instant::now();
        let fleet = start_controlled(
            &[("alpha", &alpha), ("beta", &beta)],
            &config,
            StartMode::Degraded,
        )
        .await
        .expect("starts");
        assert!(started.elapsed() < DEADLINE / 10, "{:?}", started.elapsed());
        assert!(!is_ready(&fleet.catalog(), "beta"));
        fleet.shutdown().await;
    })
    .await;
}

/// Backoff: a server whose connect always fails is retried after 0.5 s, then 1 s, 2 s, then at the
/// cap (`retry_backoff_max_ms` = 3 s) every 3 s — not faster, not slower.
#[tokio::test(start_paused = true)]
async fn retries_back_off_exponentially_up_to_the_configured_cap() {
    guarded(async {
        let beta = StubControl::new(&["b_one"], StubListing::Answer, None);
        beta.set_refuse_connect(true);
        let config = policy(DEADLINE, Duration::from_secs(3), Duration::from_secs(3600));
        let t0 = tokio::time::Instant::now();
        let fleet = start_controlled(&[("beta", &beta)], &config, StartMode::Degraded)
            .await
            .expect("starts");
        // Attempts at 0, 0.5, 1.5, 3.5, 6.5, 9.5 s.
        for (at_ms, expected) in [
            (400, 1),
            (600, 2),
            (1_400, 2),
            (1_600, 3),
            (3_400, 3),
            (3_600, 4),
            (6_400, 4),
            (6_600, 5),
            (9_400, 5),
            (9_600, 6),
        ] {
            tokio::time::sleep_until(t0 + Duration::from_millis(at_ms)).await;
            assert_eq!(beta.connects(), expected, "at {at_ms} ms");
        }
        beta.set_refuse_connect(false);
        let mut rx = fleet.subscribe();
        wait_for(&mut rx, |c| is_ready(c, "beta")).await;
        fleet.shutdown().await;
    })
    .await;
}

/// Nudge coalescing: ten concurrent `tools/call`s failing as `SessionLost` — one every 100 ms, so
/// most fail after the first one's probe already finished — trigger exactly ONE probe
/// (`tools/list`), and the server stays ready because the probe succeeds. Without the
/// generation gate in `ProbeSignal::nudge` every failure after a finished probe would probe again
/// (checked: 10 lists); without the nudge there would be none before the hour-long refresh.
#[tokio::test(start_paused = true)]
async fn ten_concurrent_failing_calls_trigger_exactly_one_probe() {
    guarded(async {
        let alpha = StubControl::new(&["a_one"], StubListing::Answer, None);
        let config = policy(DEADLINE, Duration::from_secs(1), Duration::from_secs(3600));
        let fleet = start_controlled(&[("alpha", &alpha)], &config, StartMode::Degraded)
            .await
            .expect("starts");
        let lists_at_start = alpha.lists();
        alpha.set_calls_lose_session(true);
        alpha.set_call_stagger(Duration::from_millis(100));
        let (handle, wire) = {
            let catalog = fleet.catalog();
            let (handle, wire) = catalog.route("alpha__a_one").expect("routed");
            (handle, wire.to_string())
        };
        let failures = futures::future::join_all(
            (0..10).map(|_| handle.call_tool_text(&wire, Default::default())),
        )
        .await;
        for failure in failures {
            assert_eq!(
                failure.expect_err("the call fails").kind(),
                crate::mcp_client::ToolFailureKind::SessionLost
            );
        }
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(alpha.lists() - lists_at_start, 1, "exactly one probe");
        assert!(is_ready(&fleet.catalog(), "alpha"));
        // A later failure (a call started after that probe finished) probes again: coalescing is
        // not a mute.
        alpha.set_call_stagger(Duration::ZERO);
        let _ = handle.call_tool_text(&wire, Default::default()).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(alpha.lists() - lists_at_start, 2);
        fleet.shutdown().await;
    })
    .await;
}

/// `notifications/tools/list_changed` re-lists at once: a removed tool leaves the catalog and an
/// added one joins it, in a newly published snapshot, and the change is logged naming the server
/// and the tools.
#[tokio::test(start_paused = true)]
async fn a_list_changed_notification_publishes_the_new_tool_list_and_logs_the_difference() {
    guarded(async {
        install_tracing_capture();
        let alpha = StubControl::new(&["l8_keep", "l8_gone"], StubListing::Answer, None);
        let config = policy(DEADLINE, Duration::from_secs(1), Duration::from_secs(3600));
        let fleet = start_controlled(&[("alpha", &alpha)], &config, StartMode::Degraded)
            .await
            .expect("starts");
        let before = fleet.catalog();
        alpha.set_tools(&["l8_keep", "l8_new"]);
        alpha.notify_list_changed().await;
        let mut rx = fleet.subscribe();
        wait_for(&mut rx, |c| c.lookup("alpha__l8_new").is_some()).await;
        let after = fleet.catalog();
        assert_eq!(after.tool_names(), ["alpha__l8_keep", "alpha__l8_new"]);
        assert_eq!(before.tool_names(), ["alpha__l8_gone", "alpha__l8_keep"]);
        let log = captured_log();
        let line = log
            .lines()
            .find(|line| line.contains("MCP tool catalog changed") && line.contains("l8_new"))
            .expect("the change is logged");
        assert!(line.contains("server=alpha"), "{line}");
        assert!(line.contains("added=[\"alpha__l8_new\"]"), "{line}");
        assert!(line.contains("removed=[\"alpha__l8_gone\"]"), "{line}");
        fleet.shutdown().await;
    })
    .await;
}

/// The periodic refresh: a tool list changed without a notification is picked up when
/// `refresh_interval_ms` has passed, not before.
#[tokio::test(start_paused = true)]
async fn the_periodic_refresh_picks_up_a_silent_tool_change() {
    guarded(async {
        let alpha = StubControl::new(&["p1_old"], StubListing::Answer, None);
        let refresh = Duration::from_secs(20);
        let config = policy(DEADLINE, Duration::from_secs(1), refresh);
        let fleet = start_controlled(&[("alpha", &alpha)], &config, StartMode::Degraded)
            .await
            .expect("starts");
        alpha.set_tools(&["p1_new"]);
        tokio::time::sleep(refresh - Duration::from_secs(1)).await;
        assert!(fleet.catalog().lookup("alpha__p1_old").is_some());
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert!(fleet.catalog().lookup("alpha__p1_new").is_some());
        assert!(fleet.catalog().lookup("alpha__p1_old").is_none());
        fleet.shutdown().await;
    })
    .await;
}

/// A failed probe makes the server unavailable (its tools leave the catalog) and it is
/// reconnected; when it lists again it is ready again.
#[tokio::test(start_paused = true)]
async fn a_failed_probe_makes_the_server_unavailable_until_it_lists_again() {
    guarded(async {
        let alpha = StubControl::new(&["a_one"], StubListing::Answer, None);
        let config = policy(DEADLINE, Duration::from_secs(1), Duration::from_secs(3600));
        let fleet = start_controlled(&[("alpha", &alpha)], &config, StartMode::Degraded)
            .await
            .expect("starts");
        let mut rx = fleet.subscribe();
        alpha.set_listing(StubListing::Error("p2 down"));
        alpha.notify_list_changed().await;
        wait_for(&mut rx, |c| !is_ready(c, "alpha")).await;
        assert!(fleet.catalog().tool_names().is_empty());
        alpha.set_listing(StubListing::Answer);
        wait_for(&mut rx, |c| is_ready(c, "alpha")).await;
        assert!(alpha.connects() >= 2, "a new session was opened");
        fleet.shutdown().await;
    })
    .await;
}

/// A handshake answered after the start deadline is adopted, not abandoned: the one attempt in
/// flight at the deadline is the one that makes the server ready (one connect, no second
/// handshake started meanwhile), so its session is a session the fleet owns and closes.
#[tokio::test(start_paused = true)]
async fn a_handshake_answered_after_the_deadline_is_adopted_not_abandoned() {
    guarded(async {
        let beta = StubControl::new(&["b_one"], StubListing::Answer, None);
        beta.set_connect_delay(Some(DEADLINE * 2));
        let config = policy(
            DEADLINE,
            Duration::from_millis(100),
            Duration::from_secs(3600),
        );
        let fleet = start_controlled(&[("beta", &beta)], &config, StartMode::Degraded)
            .await
            .expect("starts");
        assert!(!is_ready(&fleet.catalog(), "beta"));
        let mut rx = fleet.subscribe();
        wait_for(&mut rx, |c| is_ready(c, "beta")).await;
        assert_eq!(
            beta.connects(),
            1,
            "no second handshake while the first was in flight"
        );
        fleet.shutdown().await;
    })
    .await;
}

/// The retry leak bound (item 3), over real sockets: a server that accepts the handshake and
/// answers only keep-alives, never `initialize`. Across many retry periods (call timeout 150 ms,
/// backoff cap 20 ms, 1.5 s) the fleet has ONE handshake in flight — one `initialize` received,
/// at most one connection held — where abandoning each attempt at a deadline would have stacked
/// one kept-alive connection per attempt. The healthy server beside it is served meanwhile.
#[tokio::test]
async fn retries_never_stack_handshakes_on_a_server_that_never_answers() {
    guarded(async {
        let alpha = FakeMcpHttp::start(FakeMcpUrlShape::Plain, &["a_one"]).await;
        let beta = FakeMcpHttp::start(FakeMcpUrlShape::Plain, &["b_one"]).await;
        beta.set_init_mode(FakeInitMode::PrimedKeepAlive(Duration::from_millis(50)));
        let config = policy(
            Duration::from_millis(150),
            Duration::from_millis(20),
            Duration::from_secs(3600),
        );
        let fleet = McpFleet::start(
            &Topology::for_tests(vec![
                spec("alpha", &alpha, false),
                spec("beta", &beta, false),
            ]),
            &config,
            StartMode::Degraded,
            BTreeSet::new(),
        )
        .await
        .expect("starts");
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let catalog = fleet.catalog();
        assert!(is_ready(&catalog, "alpha"));
        assert!(!is_ready(&catalog, "beta"));
        assert_eq!(
            beta.initializes(),
            1,
            "one handshake in flight, never a second"
        );
        assert!(beta.hung_open() <= 1, "open: {}", beta.hung_open());
        fleet.shutdown().await;
    })
    .await;
}

/// Shutdown order: the supervisor stops first, then the sessions are closed, each bounded.
/// After `shutdown` returns, the ready server has seen its `DELETE`, and the server that was
/// being retried (every `initialize` answered 500, backoff cap 20 ms) sees no further attempt —
/// nothing reconnects after the close. A ready server that hangs on `DELETE` bounds the close at
/// the call timeout.
#[tokio::test]
async fn shutdown_stops_the_supervisor_then_closes_each_session_bounded() {
    guarded(async {
        let alpha = FakeMcpHttp::start(FakeMcpUrlShape::Plain, &["a_one"]).await;
        let beta = FakeMcpHttp::start(FakeMcpUrlShape::Plain, &["b_one"]).await;
        beta.set_init_mode(FakeInitMode::Http500);
        let call = Duration::from_millis(400);
        let config = policy(call, Duration::from_millis(20), Duration::from_secs(3600));
        let fleet = McpFleet::start(
            &Topology::for_tests(vec![
                spec("alpha", &alpha, false),
                spec("beta", &beta, false),
            ]),
            &config,
            StartMode::Degraded,
            BTreeSet::new(),
        )
        .await
        .expect("starts");
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(beta.initializes() >= 3, "beta is being retried");
        alpha.set_stall_deletes(true);
        let started = std::time::Instant::now();
        fleet.shutdown().await;
        let elapsed = started.elapsed();
        assert_eq!(alpha.deletes(), 1, "the ready session is closed");
        assert!(elapsed < call * 3, "the close is bounded: {elapsed:?}");
        let attempts = beta.initializes();
        let alpha_inits = alpha.initializes();
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(beta.initializes(), attempts, "no retry after shutdown");
        assert_eq!(
            alpha.initializes(),
            alpha_inits,
            "no reconnect after the close"
        );
    })
    .await;
}

/// T09: the operator-facing text of a start failure is exact — the stage names
/// (`FleetStage::as_str`), the server by config name, the deadline, the ref — and nothing else.
#[test]
fn a_fleet_errors_text_names_the_stage_the_servers_and_the_ref_exactly() {
    let name = |n: &str| ServerName::parse(n).expect("valid name");
    let ref_id = ErrorRef::generate();
    for (stage, shown) in [
        (FleetStage::Connect, "connect"),
        (FleetStage::ListTools, "tools/list"),
    ] {
        let err = FleetError::Failed {
            server: name("eng"),
            stage,
            ref_id: ref_id.clone(),
        };
        assert_eq!(
            err.to_string(),
            format!(
                "mcp_error: MCP server `eng` failed at {shown} (detail in the log under {ref_id})"
            )
        );
    }
    let err = FleetError::NotReady {
        servers: vec![name("datacenter"), name("eng")],
        deadline: Duration::from_millis(1500),
    };
    assert_eq!(
        err.to_string(),
        "mcp_error: MCP server `datacenter`, `eng` not ready (handshake and tools/list) within 1500 ms"
    );
}

// ──── T08 review fixes: no spinning, spaced probes, pinned details ────

/// The reviewer's spin: every second `tools/list` fails and each new session is told its list
/// changed right after the handshake, so every session is ready, probed at once, and fails. A
/// failed probe is a failure like any other: each cycle waits the probe gap and then the current
/// backoff, which doubles. Real time (cap 200 ms, so gap = backoff = 200 ms, a cycle ≥ 400 ms):
/// over 1.5 s at most 5 connects, and more than one (the server does get retried). Before the fix
/// (reset and reconnect at once, no gap) this was thousands of cycles.
#[tokio::test]
async fn a_server_failing_every_second_list_is_not_reconnected_in_a_loop() {
    guarded(async {
        let alpha = StubControl::new(&["a_one"], StubListing::Answer, None);
        alpha.set_fail_every_second_list(true);
        alpha.set_notify_after_connect(true);
        let config = policy(
            Duration::from_secs(5),
            Duration::from_millis(200),
            Duration::from_secs(3600),
        );
        let fleet = start_controlled(&[("alpha", &alpha)], &config, StartMode::Degraded)
            .await
            .expect("starts");
        tokio::time::sleep(Duration::from_millis(1500)).await;
        let connects = alpha.connects();
        assert!((2..=5).contains(&connects), "connects in 1.5 s: {connects}");
        assert!(alpha.lists() <= 2 * connects, "lists: {}", alpha.lists());
        fleet.shutdown().await;
    })
    .await;
}

/// Start `alpha` refusing its first two connects (attempts at 0, 0.5, 1.5 s: the backoff has
/// grown to 2 s, the cap), ready at 1.5 s. Returns the fleet and the start instant.
async fn ready_after_two_failures(alpha: &StubControl) -> (McpFleet, tokio::time::Instant) {
    alpha.set_refuse_connect(true);
    let config = policy(DEADLINE, Duration::from_secs(2), Duration::from_secs(3600));
    let t0 = tokio::time::Instant::now();
    let fleet = start_controlled(&[("alpha", alpha)], &config, StartMode::Degraded)
        .await
        .expect("starts");
    tokio::time::sleep_until(t0 + Duration::from_millis(1000)).await;
    alpha.set_refuse_connect(false);
    tokio::time::sleep_until(t0 + Duration::from_millis(1600)).await;
    assert_eq!(alpha.connects(), 3);
    assert!(is_ready(&fleet.catalog(), "alpha"));
    (fleet, t0)
}

/// Fail `alpha`'s next probe at `at` (from `t0`), and let the reconnect after it list fine.
async fn fail_probe_at(alpha: &StubControl, t0: tokio::time::Instant, at_ms: u64) {
    tokio::time::sleep_until(t0 + Duration::from_millis(at_ms)).await;
    alpha.set_listing(StubListing::Error("probe fails"));
    alpha.notify_list_changed().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    alpha.set_listing(StubListing::Answer);
}

/// The backoff reset rule: a session that stayed ready for at least `retry_backoff_max` (2 s)
/// earns a fresh backoff — ready at 1.5 s, probe fails at 4.0 s, next connect at 4.5 s (0.5 s).
#[tokio::test(start_paused = true)]
async fn a_session_ready_for_the_cap_resets_the_backoff() {
    guarded(async {
        let alpha = StubControl::new(&["a_one"], StubListing::Answer, None);
        let (fleet, t0) = ready_after_two_failures(&alpha).await;
        fail_probe_at(&alpha, t0, 4_000).await;
        tokio::time::sleep_until(t0 + Duration::from_millis(4_400)).await;
        assert_eq!(alpha.connects(), 3);
        tokio::time::sleep_until(t0 + Duration::from_millis(4_600)).await;
        assert_eq!(alpha.connects(), 4, "retried after the initial 0.5 s");
        fleet.shutdown().await;
    })
    .await;
}

/// …and one ready for less does not: ready at 1.5 s, probe fails at 2.0 s, the next connect waits
/// the current backoff (2 s) — at 4.0 s, not 2.5 s.
#[tokio::test(start_paused = true)]
async fn a_session_ready_for_less_than_the_cap_keeps_the_backoff() {
    guarded(async {
        let alpha = StubControl::new(&["a_one"], StubListing::Answer, None);
        let (fleet, t0) = ready_after_two_failures(&alpha).await;
        fail_probe_at(&alpha, t0, 2_000).await;
        tokio::time::sleep_until(t0 + Duration::from_millis(3_900)).await;
        assert_eq!(alpha.connects(), 3, "no reset after a short session");
        tokio::time::sleep_until(t0 + Duration::from_millis(4_100)).await;
        assert_eq!(alpha.connects(), 4);
        fleet.shutdown().await;
    })
    .await;
}

/// A `list_changed` storm (one every 50 ms for 5 s) costs at most one `tools/list` per probe gap
/// (0.5 s): ≤ 11 in 5 s, and the last change is not lost (the tool it added is listed).
#[tokio::test(start_paused = true)]
async fn a_list_changed_storm_is_spaced_by_the_probe_gap() {
    guarded(async {
        let alpha = StubControl::new(&["a_one"], StubListing::Answer, None);
        let config = policy(DEADLINE, Duration::from_secs(30), Duration::from_secs(3600));
        let fleet = start_controlled(&[("alpha", &alpha)], &config, StartMode::Degraded)
            .await
            .expect("starts");
        let lists = alpha.lists();
        for _ in 0..100 {
            alpha.notify_list_changed().await;
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let storm = alpha.lists() - lists;
        assert!((2..=11).contains(&storm), "lists during the storm: {storm}");
        alpha.set_tools(&["a_one", "a_last"]);
        alpha.notify_list_changed().await;
        let mut rx = fleet.subscribe();
        wait_for(&mut rx, |c| c.lookup("alpha__a_last").is_some()).await;
        fleet.shutdown().await;
    })
    .await;
}

/// A list change arriving while a probe is in flight causes exactly one more probe after it; a
/// probe with no change during it causes none.
#[tokio::test(start_paused = true)]
async fn a_list_change_during_a_probe_probes_once_more_after_it() {
    guarded(async {
        let alpha = StubControl::new(&["a_one"], StubListing::After(Duration::from_secs(1)), None);
        let config = policy(DEADLINE, Duration::from_secs(30), Duration::from_secs(3600));
        let fleet = start_controlled(&[("alpha", &alpha)], &config, StartMode::Degraded)
            .await
            .expect("starts");
        tokio::time::sleep(Duration::from_secs(2)).await;
        // No change during the probe: one list.
        let lists = alpha.lists();
        alpha.notify_list_changed().await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(alpha.lists() - lists, 1);
        // A change half-way through the probe: one more list after it, then none.
        let lists = alpha.lists();
        alpha.notify_list_changed().await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert_eq!(alpha.lists() - lists, 1, "the probe is in flight");
        alpha.notify_list_changed().await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(alpha.lists() - lists, 2);
        fleet.shutdown().await;
    })
    .await;
}

/// Only `Unreachable` and `SessionLost` nudge a probe: a call that times out does not.
#[tokio::test(start_paused = true)]
async fn a_timed_out_call_triggers_no_probe() {
    guarded(async {
        let alpha = StubControl::new(&["a_one"], StubListing::Answer, None);
        let config = policy(DEADLINE, Duration::from_secs(1), Duration::from_secs(3600));
        let fleet = start_controlled(&[("alpha", &alpha)], &config, StartMode::Degraded)
            .await
            .expect("starts");
        alpha.set_call_delay(DEADLINE * 2);
        let lists = alpha.lists();
        let (handle, wire) = {
            let catalog = fleet.catalog();
            let (handle, wire) = catalog.route("alpha__a_one").expect("routed");
            (handle, wire.to_string())
        };
        let failure = handle
            .call_tool_text(&wire, Default::default())
            .await
            .expect_err("the call times out");
        assert_eq!(failure.kind(), crate::mcp_client::ToolFailureKind::Timeout);
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert_eq!(alpha.lists(), lists, "no probe after a timeout");
        fleet.shutdown().await;
    })
    .await;
}

/// A session given up after a failed probe is closed, bounded — not just dropped. Real sockets:
/// the refresh probe's `tools/list` stalls past the call timeout, and the server stalls the
/// session `DELETE`, so the close the task awaits ends at its bound and logs that it was
/// abandoned (a dropped session would close asynchronously and log nothing).
#[tokio::test]
async fn a_session_given_up_after_a_failed_probe_is_closed() {
    guarded(async {
        install_tracing_capture();
        let alpha = FakeMcpHttp::start(FakeMcpUrlShape::Plain, &["a_one"]).await;
        let config = policy(
            Duration::from_millis(300),
            Duration::from_secs(5),
            Duration::from_millis(400),
        );
        let fleet = McpFleet::start(
            &Topology::for_tests(vec![spec("probeclose", &alpha, false)]),
            &config,
            StartMode::Degraded,
            BTreeSet::new(),
        )
        .await
        .expect("starts");
        alpha.set_stall_tools_list(true);
        alpha.set_stall_deletes(true);
        let mut rx = fleet.subscribe();
        wait_for(&mut rx, |c| !is_ready(c, "probeclose")).await;
        tokio::time::sleep(Duration::from_millis(600)).await;
        assert_eq!(alpha.deletes(), 1, "the given-up session's DELETE");
        assert!(
            captured_log().lines().any(|line| line
                .contains("MCP session close did not finish in time")
                && line.contains("server=probeclose")),
            "the close was awaited and bounded"
        );
        fleet.shutdown().await;
    })
    .await;
}

/// A probe whose `tools/list` fails on the transport is a failure, never answered from a cached
#[tokio::test]
async fn a_slow_close_does_not_count_toward_ready_uptime() {
    guarded(async {
        let alpha = FakeMcpHttp::start(FakeMcpUrlShape::Plain, &["a_one"]).await;
        alpha.set_init_mode(FakeInitMode::Http500);
        let call = Duration::from_secs(2);
        let config = policy(call, Duration::from_secs(1), Duration::from_millis(550));
        let fleet = McpFleet::start(
            &Topology::for_tests(vec![spec("slowclose", &alpha, false)]),
            &config,
            StartMode::Degraded,
            BTreeSet::new(),
        )
        .await
        .expect("degraded start");
        assert!(!is_ready(&fleet.catalog(), "slowclose"));
        alpha.set_init_mode(FakeInitMode::Healthy);
        let mut rx = fleet.subscribe();
        wait_for(&mut rx, |c| is_ready(c, "slowclose")).await;
        let attempts = alpha.discovers();
        alpha.set_stall_deletes(true);
        alpha.set_echo_tools_list(true);
        wait_for(&mut rx, |c| !is_ready(c, "slowclose")).await;
        alpha.set_echo_tools_list(false);
        // Close takes the full 2 s. A wrongly reset backoff reconnects after another
        // 500 ms. The grown 1 s backoff must still be in effect at 750 ms.
        tokio::time::sleep(call + Duration::from_millis(750)).await;
        assert_eq!(alpha.deletes(), 1);
        assert_eq!(
            alpha.discovers(),
            attempts,
            "close time must not reset backoff"
        );
        alpha.set_stall_deletes(false);
        wait_for(&mut rx, |c| is_ready(c, "slowclose")).await;
        assert_eq!(alpha.discovers(), attempts + 1);
        fleet.shutdown().await;
    })
    .await;
}

/// A probe whose `tools/list` fails on the transport is a failure, never answered from a cached
/// list. Real sockets: the server's lists carry a `ttlMs`, which rmcp 3.12.1's response cache
/// (on by default, with `serve_stale_on_error`) would keep and serve once a re-fetch fails. The
/// server then goes away; the refresh probe's connect is refused, so the server must become
/// unavailable. Without `ClientCacheConfig::disabled()` in `McpClient::from_service` the probe
/// "succeeds" with the stale list and the dead server stays ready (checked).
#[tokio::test]
async fn a_probe_failing_on_the_transport_is_not_answered_from_a_cached_list() {
    guarded(async {
        let alpha = FakeMcpHttp::start(FakeMcpUrlShape::Plain, &["a_one"]).await;
        alpha.set_tools_list_ttl_ms(Some(1));
        let config = policy(
            Duration::from_millis(300),
            Duration::from_secs(5),
            Duration::from_millis(400),
        );
        let fleet = McpFleet::start(
            &Topology::for_tests(vec![spec("stale", &alpha, false)]),
            &config,
            StartMode::Degraded,
            BTreeSet::new(),
        )
        .await
        .expect("starts");
        assert!(is_ready(&fleet.catalog(), "stale"));
        alpha.shut_down().await;
        let mut rx = fleet.subscribe();
        tokio::time::timeout(
            Duration::from_secs(3),
            wait_for(&mut rx, |c| !is_ready(c, "stale")),
        )
        .await
        .expect("the refresh probe of a server that went away fails (not served from a cache)");
        assert!(fleet.catalog().tool_names().is_empty());
        fleet.shutdown().await;
    })
    .await;
}

/// An unavailable server that stays unavailable publishes no new snapshot: the watch version does
/// not change across failed retries.
#[tokio::test(start_paused = true)]
async fn failed_retries_of_an_unavailable_server_publish_nothing() {
    guarded(async {
        let beta = StubControl::new(&["b_one"], StubListing::Answer, None);
        beta.set_refuse_connect(true);
        let config = policy(DEADLINE, Duration::from_secs(1), Duration::from_secs(3600));
        let fleet = start_controlled(&[("beta", &beta)], &config, StartMode::Degraded)
            .await
            .expect("starts");
        let mut rx = fleet.subscribe();
        rx.mark_unchanged();
        let connects = beta.connects();
        tokio::time::sleep(Duration::from_secs(5)).await;
        assert!(beta.connects() >= connects + 3, "retried");
        assert!(!rx.has_changed().expect("alive"), "no snapshot published");
        fleet.shutdown().await;
    })
    .await;
}

/// Missing granted tools are logged once by `start` (not also while starting), then once per
/// change of the missing set — not on a re-list that changes nothing.
#[tokio::test(start_paused = true)]
async fn missing_granted_tools_are_logged_once_at_start_then_per_change() {
    guarded(async {
        install_tracing_capture();
        let alpha = StubControl::new(&["a_one"], StubListing::Answer, None);
        let config = policy(DEADLINE, Duration::from_secs(1), Duration::from_secs(3600));
        let granted: BTreeSet<String> = ["alpha__t7gone_one", "alpha__t7gone_two"]
            .into_iter()
            .map(String::from)
            .collect();
        let fleet =
            McpFleet::start_over_stubs(&[("alpha", &alpha)], &config, StartMode::Degraded, granted)
                .await
                .expect("starts");
        let count = || {
            captured_log()
                .lines()
                .filter(|line| {
                    line.contains("granted MCP tool unavailable") && line.contains("t7gone_two")
                })
                .count()
        };
        assert_eq!(count(), 1, "logged once, by start");
        alpha.notify_list_changed().await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(count(), 1, "a re-list that changes nothing logs nothing");
        alpha.set_tools(&["a_one", "t7gone_one"]);
        alpha.notify_list_changed().await;
        tokio::time::sleep(Duration::from_secs(2)).await;
        assert_eq!(count(), 2, "the missing set changed");
        fleet.shutdown().await;
    })
    .await;
}

/// Dropping the fleet without `shutdown` stops its tasks: no further connect attempts.
#[tokio::test(start_paused = true)]
async fn a_dropped_fleet_stops_retrying() {
    guarded(async {
        let beta = StubControl::new(&["b_one"], StubListing::Answer, None);
        beta.set_refuse_connect(true);
        let config = policy(DEADLINE, Duration::from_secs(1), Duration::from_secs(3600));
        let fleet = start_controlled(&[("beta", &beta)], &config, StartMode::Degraded)
            .await
            .expect("starts");
        drop(fleet);
        tokio::time::sleep(Duration::from_millis(10)).await;
        let connects = beta.connects();
        tokio::time::sleep(Duration::from_secs(10)).await;
        assert_eq!(beta.connects(), connects);
    })
    .await;
}

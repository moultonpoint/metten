use super::*;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use ed25519_dalek::pkcs8::EncodePrivateKey;
use rsa::pkcs8::LineEnding;
pub(crate) fn ed_pem() -> String {
    ed25519_dalek::SigningKey::from_bytes(&[7; 32])
        .to_pkcs8_pem(LineEnding::LF)
        .unwrap()
        .to_string()
}
#[test]
fn signatures_use_canonical_finite_requests() {
    let message = signing::presign(
        &Route::Markets {
            series: Default::default(),
            min_close_ts: 1,
            max_close_ts: 901,
            cursor: None,
        },
        123,
    )
    .unwrap();
    assert_eq!(message, "123GET/trade-api/v2/markets");
    let ed = signing::Key::parse(&ed_pem()).unwrap();
    let route = Route::Socket;
    let sig = STANDARD.decode(ed.sign(&route, 123).unwrap()).unwrap();
    ed25519_dalek::SigningKey::from_bytes(&[7; 32])
        .verifying_key()
        .verify_strict(
            b"123GET/trade-api/ws/v2",
            &ed25519_dalek::Signature::from_slice(&sig).unwrap(),
        )
        .unwrap();
    for bad in ["garbage".into(), "x".repeat(16385)] {
        assert!(signing::Key::parse(&bad).is_err());
    }
}
/// Checks our signing against OpenSSL, so one library is not vouching for itself.
/// Needs OpenSSL 3 or later on the PATH.
#[test]
fn openssl_keys_load_and_openssl_accepts_our_signatures() {
    let dir = tempfile::tempdir().unwrap();
    let openssl = |args: &str| {
        std::process::Command::new("openssl")
            .args(args.split(' '))
            .current_dir(dir.path())
            .output()
            .expect("this test needs OpenSSL 3 or later on the PATH")
    };
    let made = |args| {
        let out = openssl(args);
        assert!(
            out.status.success(),
            "needs OpenSSL 3 or later: {args}: {out:?}"
        );
    };
    made("genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:2048 -out pkcs8.pem");
    made("rsa -traditional -in pkcs8.pem -out pkcs1.pem");
    made("rsa -in pkcs8.pem -pubout -out public.pem");
    let message = b"123GET/trade-api/ws/v2";
    std::fs::write(dir.path().join("message"), message).unwrap();
    std::fs::write(dir.path().join("other"), b"124GET/trade-api/ws/v2").unwrap();
    let verify = |salt: u8, file: &str| {
        openssl(&format!(
            "dgst -sha256 -verify public.pem -signature signature -sigopt rsa_padding_mode:pss \
             -sigopt rsa_pss_saltlen:{salt} -sigopt rsa_mgf1_md:sha256 {file}"
        ))
        .status
        .success()
    };
    for (file, header) in [
        ("pkcs8.pem", "-----BEGIN PRIVATE KEY-----"),
        ("pkcs1.pem", "-----BEGIN RSA PRIVATE KEY-----"),
    ] {
        let pem = std::fs::read_to_string(dir.path().join(file)).unwrap();
        assert!(pem.starts_with(header));
        let key = signing::Key::parse(&format!(" \n{pem}\n")).unwrap();
        assert_eq!(key.kind(), "rsa");
        let signature = STANDARD
            .decode(key.sign(&Route::Socket, 123).unwrap())
            .unwrap();
        assert_eq!(signature.len(), 256);
        std::fs::write(dir.path().join("signature"), signature).unwrap();
        assert!(verify(32, "message"), "{file}");
        assert!(!verify(20, "message"), "the salt is not 32 bytes");
        assert!(!verify(32, "other"));
    }
    made("genpkey -algorithm RSA -pkeyopt rsa_keygen_bits:1024 -out short.pem");
    let short = std::fs::read_to_string(dir.path().join("short.pem")).unwrap();
    assert!(signing::Key::parse(&short).is_err());
    // Ed25519 signatures are deterministic: this one is OpenSSL's for the same key and message.
    assert_eq!(
        signing::Key::parse(&ed_pem())
            .unwrap()
            .sign(&Route::Socket, 123)
            .unwrap(),
        "81KW/qj6lJQNtk8W0aK303eOq4wcrkuf7n26jqO6RWfZdFv9RPlLhLqWyse9qxKrnHY0xr8fNQ8udaKBWlg1Dg=="
    );
}
#[test]
fn routes_cannot_escape_manifest() {
    assert_eq!(
        Route::Series(Default::default()).path().unwrap(),
        "/trade-api/v2/series/KXBTC15M"
    );
    for bad in ["../../orders", "KXBTC15M-a?x=y", "KXBTC15M-a/b", "OTHER"] {
        assert!(Route::Market(bad.into()).path().is_err());
    }
    for route in [
        Route::Markets {
            series: Default::default(),
            min_close_ts: 1,
            max_close_ts: 4000,
            cursor: None,
        },
        Route::Markets {
            series: Default::default(),
            min_close_ts: 1,
            max_close_ts: 2,
            cursor: Some("bad\ncursor".into()),
        },
    ] {
        assert!(route.path().is_err());
    }
    assert_eq!(Environment::Demo.account(), "kalshi:demo");
    assert_ne!(
        Environment::Demo.account(),
        Environment::Production.account()
    );
}
#[tokio::test(start_paused = true)]
async fn budgets_count_attempts_and_expire_before_spending() {
    use budget::{Budget, Traffic};
    let mut budget = Budget::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    for _ in 0..5 {
        budget.attempt(Traffic::Read, deadline).unwrap();
    }
    assert_eq!(
        budget.attempt(Traffic::Read, deadline),
        Err(Failure::Budget)
    );
    assert_eq!(budget.attempts, [5, 0, 0]);
    tokio::time::advance(Duration::from_secs(1)).await;
    budget.attempt(Traffic::Read, deadline).unwrap();
    tokio::time::advance(Duration::from_secs(9)).await;
    assert_eq!(
        budget.attempt(Traffic::Read, deadline),
        Err(Failure::Deadline)
    );
    assert_eq!(budget.attempts, [6, 0, 0]);
}
#[tokio::test]
async fn full_intake_revokes_without_waiting_and_obsolete_results_stay_revoked() {
    let (tx, mut rx) = intake();
    let fence = Fence::new();
    for _ in 0..RAW_SLOTS {
        admit(
            &tx,
            &fence,
            Intake::new(
                Provider::Kalshi,
                &fence,
                memory::Memory::default().copy(&[1]).unwrap(),
                Instant::now(),
            ),
        )
        .unwrap();
    }
    assert_eq!(
        admit(
            &tx,
            &fence,
            Intake::new(
                Provider::Kalshi,
                &fence,
                memory::Memory::default().copy(&[2]).unwrap(),
                Instant::now()
            )
        ),
        Err(Failure::Capacity)
    );
    assert!(!fence.current(rx.recv().await.unwrap().generation));
    let (stop, mut cancel) = watch::channel(false);
    stop.send_replace(true);
    assert_eq!(
        bounded(
            &mut cancel,
            Instant::now() + SHUTDOWN,
            std::future::pending::<Result<(), Failure>>()
        )
        .await,
        Err(Failure::Stopped)
    );
}
#[tokio::test]
async fn shutdown_retains_nonresponsive_worker_then_explicitly_recovers() {
    let mut owner = Coordinator::new();
    let (finish, wait) = std::sync::mpsc::channel();
    owner.worker = Some(std::thread::spawn(move || {
        wait.recv().unwrap();
    }));
    let old = owner.fence(Provider::Kalshi);
    let token = old.token();
    assert_eq!(
        owner
            .shutdown(Instant::now() + Duration::from_millis(10))
            .await,
        Err(Failure::StillStopping)
    );
    assert!(!old.current(token));
    assert!(owner.worker.is_some());
    assert_eq!(owner.recover(false), Err(Failure::StillStopping));
    finish.send(()).unwrap();
    owner.shutdown(Instant::now() + SHUTDOWN).await.unwrap();
    assert!(owner.finished());
    owner.recover(false).unwrap();
    assert!(!old.current(token));
    assert!(owner.fence(Provider::Kalshi).current(1));
}
#[tokio::test]
async fn owned_async_exit_is_observed_and_deadline_cancels_work() {
    let mut owner = Coordinator::new();
    let mut cancel = owner.cancellation(Provider::Kalshi);
    owner
        .spawn(Provider::Kalshi, async move {
            let _ = cancel.changed().await;
        })
        .unwrap();
    owner.shutdown(Instant::now() + SHUTDOWN).await.unwrap();
    assert!(owner.tasks.is_empty());
    let (_, mut stop) = watch::channel(false);
    assert_eq!(
        bounded(
            &mut stop,
            Instant::now() + Duration::from_millis(1),
            std::future::pending::<Result<(), Failure>>()
        )
        .await,
        Err(Failure::Stopped)
    );
}
#[tokio::test]
async fn controlled_http_rejects_redirect_and_large_body() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    for response in [
        "HTTP/1.1 302 Found\r\nLocation: http://127.0.0.1:1/secret\r\nContent-Length: 0\r\n\r\n"
            .to_string(),
        format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n",
            MAX_BYTES + 1
        ),
    ] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            let n = socket.read(&mut request).await.unwrap();
            assert!(
                std::str::from_utf8(&request[..n])
                    .unwrap()
                    .starts_with("GET / HTTP/1.1")
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        });
        assert!(
            transport::test_body(&format!("http://{address}/"))
                .await
                .is_err()
        );
        task.await.unwrap();
    }
}
#[tokio::test]
async fn controlled_websocket_enforces_frame_limit() {
    use futures_util::{SinkExt, StreamExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
        let _ = socket
            .send(tokio_tungstenite::tungstenite::Message::Text(
                "x".repeat(MAX_BYTES + 1).into(),
            ))
            .await;
    });
    let (mut socket, _) = tokio_tungstenite::connect_async_with_config(
        format!("ws://{address}"),
        Some(transport::config()),
        false,
    )
    .await
    .unwrap();
    assert!(socket.next().await.unwrap().is_err());
    drop(socket);
    peer.await.unwrap();
}
#[test]
fn credential_records_validate_before_mutation_and_readback_is_required() {
    use crate::provider_credential::{Credentials, Mutation, Status, Store};
    #[derive(Default)]
    struct Memory {
        items: [Option<Vec<u8>>; 2],
        fail: bool,
        ambiguous: bool,
    }
    impl Store for Memory {
        fn read(&mut self, e: Environment) -> Result<Option<Vec<u8>>, Failure> {
            Ok(self.items[usize::from(e == Environment::Production)].clone())
        }
        fn mutate(&mut self, e: Environment, _: Mutation, b: Option<&[u8]>) -> Result<(), Failure> {
            if self.fail {
                return Err(Failure::Unavailable);
            }
            if !self.ambiguous {
                self.items[usize::from(e == Environment::Production)] = b.map(Vec::from);
            }
            Ok(())
        }
    }
    let mut owner = Coordinator::new();
    owner.revoke();
    let mut credentials = Credentials::new(Memory::default());
    let env = Environment::Demo;
    let pem = ed_pem();
    assert_eq!(
        credentials.change(env, Mutation::Save, Some(("id", "bad")), &mut owner),
        Err(Failure::InvalidCredential)
    );
    assert_eq!(credentials.status(env), Ok(Status::Missing));
    credentials
        .change(env, Mutation::Save, Some(("id", &pem)), &mut owner)
        .unwrap();
    assert_eq!(
        credentials.change(env, Mutation::Save, Some(("other", &pem)), &mut owner),
        Err(Failure::AlreadySaved)
    );
    credentials
        .change(env, Mutation::Replace, Some(("other", &pem)), &mut owner)
        .unwrap();
    assert_eq!(
        credentials.status(env),
        Ok(Status::Saved {
            key_id: "other".into(),
            key_type: "ed25519"
        })
    );
    assert_eq!(
        credentials.status(Environment::Production),
        Ok(Status::Missing)
    );
    credentials
        .change(env, Mutation::Remove, None, &mut owner)
        .unwrap();
    assert_eq!(
        credentials.change(env, Mutation::Remove, None, &mut owner),
        Err(Failure::Missing)
    );
    let mut failed = Credentials::new(Memory {
        fail: true,
        ..Memory::default()
    });
    assert_eq!(
        failed.change(env, Mutation::Save, Some(("id", &pem)), &mut owner),
        Err(Failure::Unavailable)
    );
    let mut ambiguous = Credentials::new(Memory {
        ambiguous: true,
        ..Memory::default()
    });
    assert_eq!(
        ambiguous.change(env, Mutation::Save, Some(("id", &pem)), &mut owner),
        Err(Failure::Ambiguous)
    );
}

#[tokio::test(start_paused = true)]
async fn retry_is_bounded_and_stop_interrupts_backoff() {
    let mut retry = budget::Retry::new(7);
    for seconds in [5, 10, 20, 40, 60] {
        let delay = retry.delay(Failure::Transport).unwrap();
        if seconds == 60 {
            assert_eq!(delay, Duration::from_secs(60));
        } else {
            assert!(delay > Duration::from_secs(seconds));
        }
        assert!(delay <= Duration::from_secs(seconds) + Duration::from_millis(250));
    }
    assert!(retry.slow());
    // A credit at the failure instant would be ignored; step so this one starts the interval.
    tokio::time::advance(Duration::from_secs(1)).await;
    retry.usable(Instant::now());
    tokio::time::advance(Duration::from_secs(29)).await;
    retry.usable(Instant::now());
    assert!(retry.slow());
    tokio::time::advance(Duration::from_secs(1)).await;
    retry.usable(Instant::now());
    assert!(!retry.slow());
    assert!(budget::Retry::new(1).delay(Failure::Denied).is_none());
    let (stop, mut cancel) = watch::channel(false);
    let task = tokio::spawn(async move {
        bounded(
            &mut cancel,
            Instant::now() + Duration::from_secs(30),
            async {
                tokio::time::sleep(Duration::from_secs(20)).await;
                Ok(())
            },
        )
        .await
    });
    tokio::task::yield_now().await;
    stop.send_replace(true);
    assert_eq!(task.await.unwrap(), Err(Failure::Stopped));
}
#[test]
fn controls_have_exact_fixed_provider_scope() {
    let coinbase = Control::Coinbase { subscribe: true }
        .encode(Provider::Coinbase, Default::default())
        .unwrap();
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&coinbase).unwrap(),
        serde_json::json!({"type":"subscribe","product_ids":["BTC-USD"],"channels":["matches","heartbeat"]})
    );
    assert!(
        Control::Coinbase { subscribe: true }
            .encode(Provider::Kalshi, Default::default())
            .is_err()
    );
    assert!(
        Control::KalshiSubscribe {
            id: 1,
            channel: Channel::Book,
            markets: vec!["OTHER".into()]
        }
        .encode(Provider::Kalshi, Default::default())
        .is_err()
    );
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(
            &Control::KalshiIndexes {
                id: 2,
                sid: 1,
                token: None
            }
            .encode(Provider::Kalshi, Default::default())
            .unwrap()
        )
        .unwrap(),
        serde_json::json!({"id":2,"cmd":"update_subscription","params":{"sid":1,"action":"indexlist"}})
    );
    assert!(
        Control::KalshiSubscribe {
            id: 1,
            channel: Channel::Lifecycle,
            markets: vec!["KXBTC15M-A".into()]
        }
        .encode(Provider::Kalshi, Default::default())
        .is_err()
    );
}
/// The three 15-minute series, each with its asset's Coinbase product, Kraken pair and index.
const SERIES: [(&str, &str, &str, &str); 3] = [
    ("KXBTC15M", "BTC-USD", "BTC/USD", "BRTI"),
    ("KXETH15M", "ETH-USD", "ETH/USD", "ETHUSD_RTI"),
    ("KXSOL15M", "SOL-USD", "SOL/USD", "SOLUSD_RTI"),
];
#[test]
fn each_series_asks_for_only_its_own_markets_prices_and_index() {
    use metten_engine::strategy::MarketSeries;
    for (ticker, product, pair, index) in SERIES {
        let series = MarketSeries::find(ticker).unwrap();
        assert_eq!(
            Route::Series(series).path().unwrap(),
            format!("/trade-api/v2/series/{ticker}")
        );
        assert!(
            Route::Markets {
                series,
                min_close_ts: 1,
                max_close_ts: 2,
                cursor: None
            }
            .path()
            .unwrap()
            .contains(&format!("?series_ticker={ticker}&"))
        );
        let sent = |provider, control: Control| {
            control
                .encode(provider, series)
                .map(|text| serde_json::from_str::<serde_json::Value>(&text).unwrap())
        };
        assert_eq!(
            sent(Provider::Coinbase, Control::Coinbase { subscribe: true }).unwrap()["product_ids"],
            serde_json::json!([product])
        );
        assert_eq!(
            sent(Provider::Kraken, Control::Kraken { subscribe: true }).unwrap()["params"]["symbol"],
            serde_json::json!([pair])
        );
        let subscribe = |channel, markets| {
            sent(
                Provider::Kalshi,
                Control::KalshiSubscribe {
                    id: 1,
                    channel,
                    markets,
                },
            )
        };
        assert_eq!(
            subscribe(Channel::Brti, vec![]).unwrap()["params"]["index_ids"],
            serde_json::json!([index])
        );
        for (other, ..) in SERIES {
            assert_eq!(
                subscribe(Channel::Book, vec![format!("{other}-A")]).is_ok(),
                other == ticker,
                "{ticker} subscribing to {other}"
            );
        }
    }
}
#[test]
fn each_series_accepts_only_its_own_asset_from_every_provider() {
    use metten_engine::strategy::MarketSeries;
    for (ticker, ..) in SERIES {
        let asset = MarketSeries::find(ticker).unwrap().asset;
        for (other, product, pair, index) in SERIES {
            let own = other == ticker;
            let trade = format!(
                r#"{{"type":"last_match","product_id":"{product}","trade_id":10,"price":"150.25","time":"2026-11-16T00:00:00Z"}}"#
            );
            assert_eq!(
                coinbase::Coinbase::new(asset)
                    .decode(trade.as_bytes(), |_| Ok(()))
                    .is_ok(),
                own,
                "{ticker} reading {product}"
            );
            let trade = format!(
                r#"{{"channel":"trade","type":"snapshot","data":[{{"symbol":"{pair}","price":150.25,"trade_id":10,"timestamp":"2026-11-16T00:00:00Z"}}]}}"#
            );
            assert_eq!(
                kraken::Kraken::new(asset)
                    .decode(trade.as_bytes(), |_| Ok(()))
                    .is_ok(),
                own,
                "{ticker} reading {pair}"
            );
            let mut kalshi = kalshi::Kalshi::new(memory::Memory::default(), asset);
            let ack = r#"{"type":"subscribed","msg":{"sid":3,"channel":"cfbenchmarks_value"}}"#;
            let listed = r#"{"type":"cfbenchmarks_value_indexlist","sid":3,"seq":1,"msg":{"index_ids":["BRTI","ETHUSD_RTI","SOLUSD_RTI"]}}"#;
            for frame in [ack, listed] {
                kalshi.decode(frame.as_bytes(), &[], |_| Ok(())).unwrap();
            }
            let tick = format!(
                r#"{{"type":"cfbenchmarks_value","sid":3,"seq":2,"msg":{{"index_id":"{index}","data":"{{\"id\":\"{index}\",\"time\":1,\"value\":\"150.25\"}}"}}}}"#
            );
            assert_eq!(
                kalshi.decode(tick.as_bytes(), &[], |_| Ok(())).is_ok(),
                own,
                "{ticker} reading {index}"
            );
        }
    }
}
#[tokio::test]
async fn worker_exit_and_queue_are_owned_until_confirmed() {
    let mut owner = Coordinator::new();
    let (tx, rx) = intake();
    let (seen, received) = std::sync::mpsc::channel();
    owner
        .start_worker(rx, move |item| {
            seen.send(item.bytes.as_slice().to_vec()).unwrap();
        })
        .unwrap();
    let fence = owner.fence(Provider::Coinbase);
    admit(
        &tx,
        &fence,
        Intake::new(
            Provider::Coinbase,
            &fence,
            memory::Memory::default().copy(&[42]).unwrap(),
            Instant::now(),
        ),
    )
    .unwrap();
    // Avoid blocking the runtime while the native worker is scheduled.
    let output = tokio::task::spawn_blocking(move || received.recv_timeout(Duration::from_secs(1)))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(output, vec![42]);
    owner.shutdown(Instant::now() + SHUTDOWN).await.unwrap();
    assert!(owner.worker.is_none());
}

#[tokio::test]
async fn exact_outgoing_control_and_nonresponsive_peer_cancel_close_transport() {
    use futures_util::StreamExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
        let text = socket.next().await.unwrap().unwrap().into_text().unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&text).unwrap(),
            serde_json::json!({"type":"subscribe","product_ids":["BTC-USD"],"channels":["matches","heartbeat"]})
        );
        assert!(
            socket
                .next()
                .await
                .is_none_or(|m| m.is_err() || m.unwrap().is_close())
        );
    });
    let fence = Fence::new();
    let generation = fence.token();
    let mut connection =
        transport::local_connection(address, Provider::Coinbase, fence.clone()).await;
    let transport = transport::Transport::new(Environment::Demo).unwrap();
    let (_signal, mut stop) = watch::channel(false);
    transport
        .send(
            &mut connection,
            &Control::Coinbase { subscribe: true },
            &mut stop,
            Instant::now() + SHUTDOWN,
        )
        .await
        .unwrap();
    assert_eq!(
        transport
            .receive(
                &mut connection,
                &mut stop,
                Instant::now() + Duration::from_millis(10)
            )
            .await
            .map(|_| ()),
        Err(Failure::Deadline)
    );
    assert!(!fence.current(generation));
    assert_eq!(
        transport
            .send(
                &mut connection,
                &Control::Coinbase { subscribe: true },
                &mut stop,
                Instant::now() + SHUTDOWN
            )
            .await,
        Err(Failure::Stopped)
    );
    peer.await.unwrap();
}

#[test]
fn canceled_reservations_release_capacity_without_counting_an_attempt() {
    let budget = Arc::new(std::sync::Mutex::new(budget::Budget::new()));
    let deadline = Instant::now() + SHUTDOWN;
    let reserved =
        budget::Permit::reserve(budget.clone(), budget::Traffic::Read, deadline).unwrap();
    assert_eq!(budget.lock().unwrap().attempts, [0, 0, 0]);
    drop(reserved);
    for _ in 0..5 {
        let mut permit =
            budget::Permit::reserve(budget.clone(), budget::Traffic::Read, deadline).unwrap();
        permit.start().unwrap();
    }
    assert_eq!(budget.lock().unwrap().attempts, [5, 0, 0]);
    assert!(matches!(
        budget::Permit::reserve(budget, budget::Traffic::Read, deadline),
        Err(Failure::Budget)
    ));
}

#[tokio::test(start_paused = true)]
async fn expired_work_is_never_polled_and_late_success_is_not_current() {
    let (_signal, mut stop) = watch::channel(false);
    let called = std::sync::atomic::AtomicBool::new(false);
    assert_eq!(
        bounded(&mut stop, Instant::now(), async {
            called.store(true, Ordering::SeqCst);
            Ok(())
        })
        .await,
        Err(Failure::Deadline)
    );
    assert!(!called.load(Ordering::SeqCst));
}

#[test]
fn adapter_memory_is_charged_before_growth_and_follows_retained_payloads() {
    let memory = memory::Memory::default();
    let held = memory.reserve(memory::ADAPTER_BYTES - 3).unwrap();
    let bytes = memory.copy(&[1, 2, 3]).unwrap();
    assert_eq!(memory.used(), memory::ADAPTER_BYTES);
    assert!(matches!(memory.copy(&[4]), Err(Failure::Capacity)));
    drop(bytes);
    assert_eq!(memory.used(), memory::ADAPTER_BYTES - 3);
    drop(held);
    assert_eq!(memory.used(), 0);
}
#[tokio::test]
async fn worker_rejects_old_buffering_and_accepts_a_new_explicit_generation() {
    let mut owner = Coordinator::new();
    let (tx, rx) = intake();
    let (seen, mut received) = tokio::sync::mpsc::channel(1);
    owner
        .start_worker(rx, move |item| {
            seen.try_send(item.bytes.as_slice().to_vec()).unwrap();
        })
        .unwrap();
    let old = owner.fence(Provider::Coinbase);
    admit(
        &tx,
        &old,
        Intake::new(
            Provider::Coinbase,
            &old,
            memory::Memory::default().copy(&[1]).unwrap(),
            Instant::now() - MAX_INTAKE_AGE - Duration::from_secs(1),
        ),
    )
    .unwrap();
    tokio::time::timeout(SHUTDOWN, async {
        while old.current(old.token()) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(received.try_recv().is_err());
    owner.recover_provider(Provider::Coinbase, false).unwrap();
    let fresh = owner.fence(Provider::Coinbase);
    admit(
        &tx,
        &fresh,
        Intake::new(
            Provider::Coinbase,
            &fresh,
            memory::Memory::default().copy(&[2]).unwrap(),
            Instant::now(),
        ),
    )
    .unwrap();
    assert_eq!(
        tokio::time::timeout(SHUTDOWN, received.recv())
            .await
            .unwrap(),
        Some(vec![2])
    );
    owner.shutdown(Instant::now() + SHUTDOWN).await.unwrap();
}
#[tokio::test(start_paused = true)]
async fn revocation_interrupts_permit_wait_without_queue_capacity() {
    let fence = Fence::new();
    let task_fence = fence.clone();
    let work = tokio::spawn(async move {
        task_fence
            .run(
                Instant::now() + SHUTDOWN,
                std::future::pending::<Result<(), Failure>>(),
            )
            .await
    });
    tokio::task::yield_now().await;
    fence.revoke();
    assert_eq!(work.await.unwrap(), Err(Failure::Stopped));
}
#[tokio::test]
async fn partial_frame_timeout_drops_socket_and_never_returns_partial_data() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
        socket.get_mut().write_all(&[0x81, 5, b'a']).await.unwrap();
        let mut b = [0; 1];
        assert_eq!(socket.get_mut().read(&mut b).await.unwrap(), 0);
    });
    let fence = Fence::new();
    let mut connection =
        transport::local_connection(address, Provider::Kraken, fence.clone()).await;
    let transport = transport::Transport::new(Environment::Demo).unwrap();
    let (_signal, mut stop) = watch::channel(false);
    assert!(matches!(
        transport
            .receive(
                &mut connection,
                &mut stop,
                Instant::now() + Duration::from_millis(30)
            )
            .await,
        Err(Failure::Deadline)
    ));
    assert!(!fence.current(fence.token()));
    peer.await.unwrap();
}

#[tokio::test]
async fn outgoing_get_ledger_counts_transient_retries_and_refuses_permanent_errors() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    for transient in [false, true] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let peer = tokio::spawn(async move {
            for attempt in 0..if transient { 2 } else { 1 } {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = [0; 4096];
                let n = socket.read(&mut request).await.unwrap();
                assert!(
                    std::str::from_utf8(&request[..n])
                        .unwrap()
                        .starts_with("GET /trade-api/v2/exchange/status HTTP/1.1\r\n")
                );
                let status = if transient && attempt == 0 {
                    "503 Service Unavailable"
                } else if transient {
                    "200 OK"
                } else {
                    "404 Not Found"
                };
                socket.write_all(format!("HTTP/1.1 {status}\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}").as_bytes()).await.unwrap();
            }
        });
        let transport = transport::Transport::controlled(address);
        let (_signal, mut stop) = watch::channel(false);
        let fence = Fence::new();
        let result = transport
            .get(
                &Route::ExchangeStatus,
                &mut stop,
                Instant::now() + Duration::from_secs(9),
                &fence,
            )
            .await;
        if transient {
            assert_eq!(result.unwrap().as_slice(), b"{}");
        } else {
            assert!(matches!(result, Err(Failure::Protocol)));
        }
        assert_eq!(
            transport.attempts(Provider::Kalshi).unwrap(),
            [if transient { 2 } else { 1 }, 0, 0]
        );
        peer.await.unwrap();
    }
}
#[tokio::test]
async fn denied_handshake_is_one_attempt_and_invalid_credential_is_zero() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0; 4096];
        let n = socket.read(&mut request).await.unwrap();
        let request = std::str::from_utf8(&request[..n]).unwrap().to_lowercase();
        assert!(request.starts_with("get /trade-api/ws/v2 http/1.1"));
        assert!(request.contains("kalshi-access-key: controlled"));
        socket
            .write_all(
                b"HTTP/1.1 401 Unauthorized\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await
            .unwrap();
    });
    let transport = transport::Transport::controlled(address);
    let (_signal, mut stop) = watch::channel(false);
    let fence = Fence::new();
    assert!(matches!(
        transport
            .connect(
                Provider::Kalshi,
                None,
                &mut stop,
                Instant::now() + SHUTDOWN,
                &fence
            )
            .await,
        Err(Failure::Missing)
    ));
    assert_eq!(transport.attempts(Provider::Kalshi).unwrap(), [0, 0, 0]);
    let key = signing::Key::parse(&ed_pem()).unwrap();
    assert!(matches!(
        transport
            .connect(
                Provider::Kalshi,
                Some(("controlled", &key)),
                &mut stop,
                Instant::now() + SHUTDOWN,
                &fence
            )
            .await,
        Err(Failure::Denied)
    ));
    assert_eq!(transport.attempts(Provider::Kalshi).unwrap(), [0, 1, 0]);
    peer.await.unwrap();
}

#[tokio::test]
async fn partial_control_send_is_canceled_once_and_connection_is_discarded() {
    use tokio::io::AsyncReadExt;
    let (client, mut peer) = tokio::io::duplex(8);
    let mut socket = tokio_tungstenite::WebSocketStream::from_raw_socket(
        client,
        tokio_tungstenite::tungstenite::protocol::Role::Client,
        Some(transport::config()),
    )
    .await;
    let budget = Arc::new(std::sync::Mutex::new(budget::Budget::new()));
    let deadline = Instant::now() + SHUTDOWN;
    let mut permit =
        budget::Permit::reserve(budget.clone(), budget::Traffic::Control, deadline).unwrap();
    let (signal, mut stop) = watch::channel(false);
    let peer_task = tokio::spawn(async move {
        let mut first = [0; 1];
        peer.read_exact(&mut first).await.unwrap();
        signal.send_replace(true);
        let mut remainder = Vec::new();
        peer.read_to_end(&mut remainder).await.unwrap();
    });
    let command = Control::Coinbase { subscribe: true }
        .encode(Provider::Coinbase, Default::default())
        .unwrap();
    assert_eq!(
        transport::send_control(&mut socket, command, &mut permit, &mut stop, deadline).await,
        Err(Failure::Stopped)
    );
    drop(socket);
    peer_task.await.unwrap();
    assert_eq!(budget.lock().unwrap().attempts, [0, 0, 1]);
}
#[tokio::test]
async fn body_stream_deadline_releases_owned_memory_and_connection() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0; 4096];
        assert!(socket.read(&mut request).await.unwrap() > 0);
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 6\r\n\r\nabc")
            .await
            .unwrap();
        let mut b = [0; 1];
        assert_eq!(socket.read(&mut b).await.unwrap(), 0);
    });
    let transport = transport::Transport::controlled(address);
    let (_signal, mut stop) = watch::channel(false);
    let fence = Fence::new();
    assert!(matches!(
        transport
            .get(
                &Route::ExchangeStatus,
                &mut stop,
                Instant::now() + Duration::from_millis(30),
                &fence
            )
            .await,
        Err(Failure::Deadline)
    ));
    assert_eq!(transport.attempts(Provider::Kalshi).unwrap(), [1, 0, 0]);
    assert_eq!(transport.memory().used(), 0);
    peer.await.unwrap();
}

#[tokio::test]
async fn dropping_public_receive_after_a_partial_frame_revokes_and_closes() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
        socket.get_mut().write_all(&[0x81, 5, b'a']).await.unwrap();
        let mut byte = [0; 1];
        assert_eq!(socket.get_mut().read(&mut byte).await.unwrap(), 0);
    });
    let fence = Fence::new();
    let mut connection =
        transport::local_connection(address, Provider::Kraken, fence.clone()).await;
    let transport = transport::Transport::new(Environment::Demo).unwrap();
    let (_signal, mut stop) = watch::channel(false);
    assert!(
        tokio::time::timeout(
            Duration::from_millis(30),
            transport.receive(&mut connection, &mut stop, Instant::now() + SHUTDOWN)
        )
        .await
        .is_err()
    );
    assert!(!fence.current(fence.token()));
    assert!(matches!(
        transport
            .receive(&mut connection, &mut stop, Instant::now() + SHUTDOWN)
            .await,
        Err(Failure::Stopped)
    ));
    peer.await.unwrap();
}
#[tokio::test]
async fn early_provider_return_and_panic_revoke_queued_evidence() {
    for panic in [false, true] {
        let mut owner = Coordinator::new();
        let fence = owner.fence(Provider::Kalshi);
        owner
            .spawn(Provider::Kalshi, async move {
                if panic {
                    panic!("controlled provider failure");
                }
            })
            .unwrap();
        tokio::task::yield_now().await;
        assert!(!fence.current(fence.token()));
        let (tx, _rx) = intake();
        assert_eq!(
            admit(
                &tx,
                &fence,
                Intake::new(
                    Provider::Kalshi,
                    &fence,
                    memory::Memory::default().copy(&[1]).unwrap(),
                    Instant::now()
                )
            ),
            Err(Failure::Stopped)
        );
        owner.shutdown(Instant::now() + SHUTDOWN).await.unwrap();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn aborted_nonresponsive_async_task_retains_ownership_until_actual_exit() {
    let mut owner = Coordinator::new();
    let (started, ready) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    owner
        .spawn(Provider::Kalshi, async move {
            started.send(()).unwrap();
            wait.recv().unwrap();
        })
        .unwrap();
    ready.await.unwrap();
    assert_eq!(
        owner
            .stop_provider(Provider::Kalshi, Instant::now() + Duration::from_millis(10))
            .await,
        Err(Failure::StillStopping)
    );
    assert_eq!(
        owner.recover_provider(Provider::Kalshi, false),
        Err(Failure::StillStopping)
    );
    assert!(!owner.finished());
    release.send(()).unwrap();
    owner.shutdown(Instant::now() + SHUTDOWN).await.unwrap();
    owner.recover(false).unwrap();
}
#[tokio::test]
async fn worker_panic_revokes_all_current_generations_and_requires_joined_recovery() {
    let mut owner = Coordinator::new();
    let (tx, rx) = intake();
    let kalshi = owner.fence(Provider::Kalshi);
    let spot = owner.fence(Provider::Coinbase);
    owner
        .start_worker(rx, |_| panic!("controlled worker failure"))
        .unwrap();
    admit(
        &tx,
        &spot,
        Intake::new(
            Provider::Coinbase,
            &spot,
            memory::Memory::default().copy(&[1]).unwrap(),
            Instant::now(),
        ),
    )
    .unwrap();
    tokio::time::timeout(SHUTDOWN, async {
        while spot.current(spot.token()) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert!(!kalshi.current(kalshi.token()));
    assert_eq!(
        owner.recover_provider(Provider::Kalshi, false),
        Err(Failure::StillStopping)
    );
    assert_eq!(
        owner.shutdown(Instant::now() + SHUTDOWN).await,
        Err(Failure::Unavailable)
    );
    owner.shutdown(Instant::now() + SHUTDOWN).await.unwrap();
    owner.recover(false).unwrap();
}

#[tokio::test(start_paused = true)]
async fn waiting_reservations_cannot_accumulate_a_later_burst() {
    let budget = Arc::new(std::sync::Mutex::new(budget::Budget::new()));
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut held = Vec::new();
    for _ in 0..5 {
        held.push(
            budget::Permit::reserve(budget.clone(), budget::Traffic::Read, deadline).unwrap(),
        );
    }
    tokio::time::advance(Duration::from_secs(2)).await;
    assert!(matches!(
        budget::Permit::reserve(budget.clone(), budget::Traffic::Read, deadline),
        Err(Failure::Budget)
    ));
    for permit in &mut held {
        permit.start().unwrap();
    }
    assert!(matches!(
        budget::Permit::reserve(budget.clone(), budget::Traffic::Read, deadline),
        Err(Failure::Budget)
    ));
}

#[tokio::test]
async fn dropping_public_send_during_budget_wait_discards_the_connection() {
    use futures_util::StreamExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
        assert!(socket.next().await.unwrap().unwrap().is_text());
        assert!(socket.next().await.is_none_or(|result| result.is_err()));
    });
    let fence = Fence::new();
    let mut connection =
        transport::local_connection(address, Provider::Coinbase, fence.clone()).await;
    let transport = transport::Transport::new(Environment::Demo).unwrap();
    let (_signal, mut stop) = watch::channel(false);
    transport
        .send(
            &mut connection,
            &Control::Coinbase { subscribe: true },
            &mut stop,
            Instant::now() + SHUTDOWN,
        )
        .await
        .unwrap();
    assert!(
        tokio::time::timeout(
            Duration::from_millis(10),
            transport.send(
                &mut connection,
                &Control::Coinbase { subscribe: false },
                &mut stop,
                Instant::now() + SHUTDOWN
            )
        )
        .await
        .is_err()
    );
    assert!(!fence.current(fence.token()));
    assert_eq!(transport.attempts(Provider::Coinbase).unwrap(), [0, 0, 1]);
    peer.await.unwrap();
}

#[tokio::test]
async fn protocol_pong_is_counted_without_spending_subscription_capacity() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
        socket.send(Message::Ping(vec![1].into())).await.unwrap();
        assert!(socket.next().await.unwrap().unwrap().is_pong());
        socket.send(Message::Text("{}".into())).await.unwrap();
        assert!(socket.next().await.unwrap().unwrap().is_text());
    });
    let fence = Fence::new();
    let mut connection = transport::local_connection(address, Provider::Coinbase, fence).await;
    let transport = transport::Transport::new(Environment::Demo).unwrap();
    let (_signal, mut stop) = watch::channel(false);
    assert_eq!(
        transport
            .receive(&mut connection, &mut stop, Instant::now() + SHUTDOWN)
            .await
            .unwrap()
            .as_slice(),
        b"{}"
    );
    transport
        .send(
            &mut connection,
            &Control::Coinbase { subscribe: true },
            &mut stop,
            Instant::now() + Duration::from_millis(200),
        )
        .await
        .unwrap();
    assert_eq!(
        transport.counters(Provider::Coinbase).unwrap(),
        [0, 0, 1, 1, 1]
    );
    peer.await.unwrap();
}
#[tokio::test]
async fn metadata_client_never_has_more_than_two_requests_in_flight() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let transport = Arc::new(transport::Transport::controlled(address));
    let mut clients = Vec::new();
    for _ in 0..3 {
        let transport = transport.clone();
        clients.push(tokio::spawn(async move {
            let (_signal, mut stop) = watch::channel(false);
            transport
                .get(
                    &Route::ExchangeStatus,
                    &mut stop,
                    Instant::now() + SHUTDOWN,
                    &Fence::new(),
                )
                .await
        }));
    }
    let mut sockets = Vec::new();
    for _ in 0..2 {
        let (mut socket, _) = listener.accept().await.unwrap();
        let mut request = [0; 4096];
        assert!(socket.read(&mut request).await.unwrap() > 0);
        sockets.push(socket);
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(25), listener.accept())
            .await
            .is_err()
    );
    let mut first = sockets.remove(0);
    first
        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
        .await
        .unwrap();
    drop(first);
    let (mut third, _) = listener.accept().await.unwrap();
    let mut request = [0; 4096];
    assert!(third.read(&mut request).await.unwrap() > 0);
    sockets.push(third);
    for mut socket in sockets {
        socket
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}")
            .await
            .unwrap();
    }
    for client in clients {
        assert_eq!(client.await.unwrap().unwrap().as_slice(), b"{}");
    }
    assert_eq!(transport.attempts(Provider::Kalshi).unwrap(), [3, 0, 0]);
}
#[tokio::test]
async fn obsolete_admission_has_a_bounded_reason_counter() {
    let fence = Fence::new();
    let item = Intake::new(
        Provider::Kalshi,
        &fence,
        memory::Memory::default().copy(&[1]).unwrap(),
        Instant::now(),
    );
    let (tx, _rx) = intake();
    fence.revoke();
    assert_eq!(admit(&tx, &fence, item), Err(Failure::Stopped));
    assert_eq!(fence.rejected(), 1);
    assert_eq!(
        fence.run(Instant::now() + SHUTDOWN, async { Ok(()) }).await,
        Err(Failure::Stopped)
    );
    assert_eq!(fence.rejected(), 2);
}

#[tokio::test(start_paused = true)]
async fn price_accepted_before_a_failure_never_starts_the_next_interval() {
    let mut retry = budget::Retry::new(1);
    for _ in 0..5 {
        retry.delay(Failure::Transport);
    }
    tokio::time::advance(Duration::from_secs(1)).await;
    let accepted = Instant::now();
    tokio::time::advance(Duration::from_secs(1)).await;
    retry.delay(Failure::Transport);
    // The worker reaches the lock only after the failure.
    retry.usable(accepted);
    tokio::time::advance(Duration::from_secs(30)).await;
    retry.usable(Instant::now());
    assert!(
        retry.slow(),
        "the pre-failure price cannot start the interval"
    );
    tokio::time::advance(Duration::from_secs(30)).await;
    retry.usable(Instant::now());
    assert!(!retry.slow());
}

#[tokio::test(start_paused = true)]
async fn slow_retry_claims_a_minute_slot_even_when_the_attempt_succeeds() {
    let mut retry = budget::Retry::new(1);
    for _ in 0..5 {
        retry.delay(Failure::Transport).unwrap();
    }
    tokio::time::advance(Duration::from_secs(60)).await;
    assert!(retry.claim(Instant::now()).is_none());
    assert_eq!(retry.claim(Instant::now()), Some(Duration::from_secs(60)));
    retry.usable(Instant::now());
    tokio::time::advance(Duration::from_secs(30)).await;
    retry.usable(Instant::now());
    assert!(!retry.slow());
    assert!(retry.claim(Instant::now()).is_none());
    assert!(retry.claim(Instant::now()).is_none());
}

#[tokio::test]
async fn queued_handshake_rechecks_backoff_after_the_first_failure() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let transport = Arc::new(transport::Transport::controlled(address));
    let fence = Fence::new();
    let (_signal, stop) = watch::channel(false);
    let mut clients = Vec::new();
    for _ in 0..2 {
        let transport = transport.clone();
        let fence = fence.clone();
        let mut stop = stop.clone();
        clients.push(tokio::spawn(async move {
            transport
                .connect(
                    Provider::Coinbase,
                    None,
                    &mut stop,
                    Instant::now() + SHUTDOWN,
                    &fence,
                )
                .await
                .map(|_| ())
        }));
    }
    let (mut socket, _) = listener.accept().await.unwrap();
    let mut request = [0; 4096];
    assert!(socket.read(&mut request).await.unwrap() > 0);
    tokio::task::yield_now().await;
    socket
        .write_all(
            b"HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
        )
        .await
        .unwrap();
    drop(socket);
    assert!(
        tokio::time::timeout(Duration::from_millis(100), listener.accept())
            .await
            .is_err()
    );
    fence.revoke();
    for client in clients {
        assert!(matches!(client.await.unwrap(), Err(Failure::Stopped)));
    }
    assert_eq!(transport.attempts(Provider::Coinbase).unwrap(), [0, 1, 0]);
}

#[tokio::test]
async fn established_socket_loss_paces_reconnect_and_restarts_usable_window() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        for _ in 0..6 {
            let (socket, _) = listener.accept().await.unwrap();
            drop(tokio_tungstenite::accept_async(socket).await.unwrap());
        }
    });
    let transport = transport::Transport::controlled(address);
    let (_signal, mut stop) = watch::channel(false);
    let fence = Fence::new();
    let mut connection = transport
        .connect(
            Provider::Coinbase,
            None,
            &mut stop,
            Instant::now() + SHUTDOWN,
            &fence,
        )
        .await
        .unwrap();
    assert_eq!(
        transport
            .receive(&mut connection, &mut stop, Instant::now() + SHUTDOWN)
            .await
            .map(|_| ()),
        Err(Failure::Transport)
    );
    assert!(!fence.current(fence.token()));
    assert!(matches!(
        transport
            .connect(
                Provider::Coinbase,
                None,
                &mut stop,
                Instant::now() + Duration::from_millis(30),
                &Fence::new()
            )
            .await,
        Err(Failure::Deadline)
    ));
    assert_eq!(transport.attempts(Provider::Coinbase).unwrap(), [0, 1, 0]);
    // Direct fixture sockets exercise each failure without waiting through real backoff.
    for failure in 2..=6 {
        let fence = Fence::new();
        let mut connection = transport::local_connection(address, Provider::Coinbase, fence).await;
        if failure == 6 {
            transport
                .retry_usable(Provider::Coinbase, Instant::now())
                .unwrap();
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(20)).await;
            tokio::time::resume();
        }
        assert_eq!(
            transport
                .receive(&mut connection, &mut stop, Instant::now() + SHUTDOWN)
                .await
                .map(|_| ()),
            Err(Failure::Transport)
        );
        assert_eq!(
            transport.slow_retry(Provider::Coinbase).unwrap(),
            failure >= 5
        );
    }
    peer.await.unwrap();
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(10)).await;
    transport
        .retry_usable(Provider::Coinbase, Instant::now())
        .unwrap();
    assert!(transport.slow_retry(Provider::Coinbase).unwrap());
    tokio::time::advance(Duration::from_secs(29)).await;
    transport
        .retry_usable(Provider::Coinbase, Instant::now())
        .unwrap();
    assert!(transport.slow_retry(Provider::Coinbase).unwrap());
    tokio::time::advance(Duration::from_secs(1)).await;
    transport
        .retry_usable(Provider::Coinbase, Instant::now())
        .unwrap();
    assert!(!transport.slow_retry(Provider::Coinbase).unwrap());
}

async fn step_clock(by: Duration) {
    tokio::time::pause();
    tokio::time::advance(by).await;
    tokio::time::resume();
}

/// A sixth production-configured connection, served after five real socket losses put its provider into
/// slow retry. Each frame passes from a local peer through `serve` into a display worker.
struct Served {
    transport: Arc<transport::Transport>,
    provider: Provider,
    worker: SourceWorker,
    start: Instant,
    frames: mpsc::UnboundedSender<String>,
    receipts: mpsc::Receiver<Intake>,
    signal: watch::Sender<bool>,
    service: tokio::task::JoinHandle<Result<(), Failure>>,
}
impl Served {
    async fn start(provider: Provider) -> Self {
        use futures_util::{SinkExt, StreamExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (frames, mut frames_rx) = mpsc::unbounded_channel::<String>();
        // The peer keeps accepting so a test can make the next attempt; the runtime ends it.
        drop(tokio::spawn(async move {
            for _ in 0..5 {
                let (socket, _) = listener.accept().await.unwrap();
                drop(tokio_tungstenite::accept_async(socket).await.unwrap());
            }
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
            while let Some(frame) = frames_rx.recv().await {
                socket
                    .send(tokio_tungstenite::tungstenite::Message::Text(frame.into()))
                    .await
                    .unwrap();
            }
            let _ = socket.next().await;
            let mut held = Vec::new();
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                held.push(tokio_tungstenite::accept_async(socket).await.unwrap());
            }
        }));
        let transport = Arc::new(transport::Transport::controlled(address));
        let key = signing::Key::parse(&ed_pem()).unwrap();
        let credential = (provider == Provider::Kalshi).then_some(("controlled", &key));
        let start = Instant::now();
        let mut worker =
            SourceWorker::prepare_display(transport.memory().clone(), Default::default()).unwrap();
        let (index, stream) = match provider {
            Provider::Kalshi => (1, metten_engine::sources::Stream::Book),
            Provider::Coinbase => (2, metten_engine::sources::Stream::Coinbase),
            Provider::Kraken => (3, metten_engine::sources::Stream::Kraken),
        };
        let mut enabled = [false; 4];
        enabled[index] = true;
        worker.membership(enabled, 0).unwrap();
        worker
            .connection(
                provider,
                worker.state.token(stream),
                metten_engine::sources::Connection::Open,
                0,
            )
            .unwrap();
        let tokens = worker.tokens();
        let (signal, stop) = watch::channel(false);
        let connect = || {
            let transport = transport.clone();
            let mut stop = stop.clone();
            async move {
                transport
                    .connect(
                        provider,
                        credential,
                        &mut stop,
                        Instant::now() + SHUTDOWN,
                        &Fence::new(),
                    )
                    .await
                    .unwrap()
            }
        };
        for _ in 0..5 {
            step_clock(Duration::from_secs(61)).await;
            let connection = connect().await;
            let (_controls, mut controls_rx) = mpsc::channel(1);
            let (intake, _receipts) = intake();
            let progress = Some(watch::channel(transport::Progress::new()).0);
            assert_eq!(
                transport
                    .serve(
                        connection,
                        &mut controls_rx,
                        intake,
                        tokens,
                        stop.clone(),
                        progress
                    )
                    .await,
                Err(Failure::Transport)
            );
        }
        assert!(transport.slow_retry(provider).unwrap());
        step_clock(Duration::from_secs(61)).await;
        let connection = connect().await;
        let (controls, mut controls_rx) = mpsc::channel(1);
        let (intake, receipts) = intake();
        let served = transport.clone();
        let service = tokio::spawn(async move {
            let _controls = controls;
            served
                .serve(
                    connection,
                    &mut controls_rx,
                    intake,
                    tokens,
                    stop,
                    Some(watch::channel(transport::Progress::new()).0),
                )
                .await
        });
        Self {
            transport,
            provider,
            worker,
            start,
            frames,
            receipts,
            signal,
            service,
        }
    }
    /// The peer sends `frame`; the worker processes it at the current controlled time.
    async fn frame(&mut self, frame: String) {
        self.frames.send(frame).unwrap();
        let item = tokio::time::timeout(SHUTDOWN, self.receipts.recv())
            .await
            .unwrap()
            .unwrap();
        let at = u64::try_from(self.start.elapsed().as_millis()).unwrap();
        self.worker.process(item, at, 0, |_| Ok(())).unwrap();
    }
    /// Processes `frame` on a worker thread with the clock paused; `between` runs once, after the engine
    /// accepts the frame's value and before `process` returns.
    async fn frame_interrupted(
        &mut self,
        frame: String,
        between: impl FnOnce(&std::sync::Mutex<budget::Retry>, &tokio::runtime::Handle) + Send,
    ) {
        self.frames.send(frame).unwrap();
        let item = tokio::time::timeout(SHUTDOWN, self.receipts.recv())
            .await
            .unwrap()
            .unwrap();
        let retry = item.retry.clone().unwrap();
        let at = u64::try_from(self.start.elapsed().as_millis()).unwrap();
        let runtime = tokio::runtime::Handle::current();
        let worker = &mut self.worker;
        tokio::time::pause();
        std::thread::scope(|scope| {
            scope
                .spawn(move || {
                    let _clock = runtime.enter();
                    let mut between = Some(between);
                    worker.process(item, at, 0, |_| {
                        if let Some(between) = between.take() {
                            between(&retry, &runtime);
                        }
                        Ok(())
                    })
                })
                .join()
                .unwrap()
                .unwrap();
        });
        tokio::time::resume();
    }
    /// Frames one second of controlled clock apart, with no step after the last.
    async fn frames(&mut self, frames: impl IntoIterator<Item = String>) {
        for (i, frame) in frames.into_iter().enumerate() {
            if i > 0 {
                step_clock(Duration::from_secs(1)).await;
            }
            self.frame(frame).await;
        }
    }
    /// Stops at once; returns whether slow retry is still on.
    async fn stop(self) -> (Arc<transport::Transport>, bool) {
        self.signal.send_replace(true);
        assert_eq!(
            tokio::time::timeout(SHUTDOWN, self.service)
                .await
                .unwrap()
                .unwrap(),
            Err(Failure::Stopped)
        );
        let slow = self.transport.slow_retry(self.provider).unwrap();
        (self.transport, slow)
    }
}

fn coinbase_match(trade_id: u64) -> String {
    let kind = if trade_id == 10 {
        "last_match"
    } else {
        "match"
    };
    format!(
        r#"{{"type":"{kind}","product_id":"BTC-USD","trade_id":{trade_id},"price":"68000.12","time":"2026-11-16T00:00:00Z"}}"#
    )
}
fn coinbase_heartbeat(last_trade_id: u64) -> String {
    format!(r#"{{"type":"heartbeat","product_id":"BTC-USD","last_trade_id":{last_trade_id}}}"#)
}
fn brti_index_list(seq: u64, present: bool) -> String {
    let ids = if present { r#"["BRTI"]"# } else { "[]" };
    format!(
        r#"{{"type":"cfbenchmarks_value_indexlist","sid":3,"seq":{seq},"msg":{{"index_ids":{ids}}}}}"#
    )
}

#[tokio::test]
async fn price_thirty_seconds_after_the_first_ends_slow_retry_even_when_stopped_at_once() {
    let mut served = Served::start(Provider::Coinbase).await;
    // 31 prices one second apart span 30 s; the connection stops right after the last is accepted.
    served.frames((10..41).map(coinbase_match)).await;
    let (transport, slow) = served.stop().await;
    assert!(!slow);
    let (_signal, mut stop) = watch::channel(false);
    assert!(
        transport
            .connect(
                Provider::Coinbase,
                None,
                &mut stop,
                Instant::now() + Duration::from_millis(500),
                &Fence::new()
            )
            .await
            .is_ok(),
        "the next attempt must not wait out the one-minute slow pace"
    );
}

#[tokio::test]
async fn handshake_or_twenty_nine_seconds_of_prices_keep_slow_retry() {
    let served = Served::start(Provider::Coinbase).await;
    for _ in 0..31 {
        step_clock(Duration::from_secs(1)).await;
        tokio::task::yield_now().await;
    }
    assert_eq!(
        tokio::time::timeout(SHUTDOWN, served.service)
            .await
            .unwrap()
            .unwrap(),
        Err(Failure::Deadline)
    );
    assert!(served.transport.slow_retry(Provider::Coinbase).unwrap());
    let mut served = Served::start(Provider::Coinbase).await;
    served.frames((10..40).map(coinbase_match)).await;
    assert!(served.stop().await.1);
}

#[tokio::test]
async fn slow_frame_finish_cannot_stretch_twenty_nine_seconds_of_prices() {
    let mut served = Served::start(Provider::Coinbase).await;
    served.frames((10..39).map(coinbase_match)).await;
    step_clock(Duration::from_secs(1)).await;
    // The last price is accepted at 29 s; the rest of its frame handling ends at 31 s.
    served
        .frame_interrupted(coinbase_match(39), |_, runtime| {
            runtime.block_on(tokio::time::advance(Duration::from_secs(2)))
        })
        .await;
    assert!(served.stop().await.1);
}

#[tokio::test]
async fn retry_clear_after_acceptance_keeps_that_price_out_of_the_next_interval() {
    let mut served = Served::start(Provider::Coinbase).await;
    served
        .frame_interrupted(coinbase_match(10), |retry, runtime| {
            retry.lock().unwrap().delay(Failure::Transport);
            runtime.block_on(tokio::time::advance(Duration::from_secs(1)));
        })
        .await;
    for _ in 0..30 {
        step_clock(Duration::from_secs(1)).await;
        served.frame(coinbase_heartbeat(10)).await;
    }
    served.frame(coinbase_match(11)).await;
    assert!(served.stop().await.1);
}

#[tokio::test]
async fn late_reader_cannot_stretch_twenty_nine_seconds_of_prices() {
    let mut served = Served::start(Provider::Coinbase).await;
    served.frames((10..40).map(coinbase_match)).await;
    step_clock(Duration::from_secs(2)).await;
    served.frame(coinbase_heartbeat(39)).await;
    assert!(served.stop().await.1);
}

#[tokio::test]
async fn shared_failure_between_acceptance_and_credit_restarts_the_thirty_seconds() {
    let mut served = Served::start(Provider::Coinbase).await;
    served.frames.send(coinbase_match(10)).unwrap();
    let item = tokio::time::timeout(SHUTDOWN, served.receipts.recv())
        .await
        .unwrap()
        .unwrap();
    let retry = item.retry.clone().unwrap();
    let at = u64::try_from(served.start.elapsed().as_millis()).unwrap();
    let runtime = tokio::runtime::Handle::current();
    let worker = &mut served.worker;
    tokio::time::pause();
    std::thread::scope(|scope| {
        let mut held = retry.lock().unwrap();
        let processed = scope.spawn(move || {
            let _clock = runtime.enter();
            worker.process(item, at, 0, |_| Ok(()))
        });
        // The clock is paused, so the price is accepted no later than this failure, which its credit follows.
        held.delay(Failure::Transport);
        drop(held);
        processed.join().unwrap().unwrap();
    });
    tokio::time::resume();
    for _ in 0..31 {
        step_clock(Duration::from_secs(1)).await;
        served.frame(coinbase_heartbeat(10)).await;
    }
    served.frame(coinbase_match(11)).await;
    assert!(served.stop().await.1);
}

#[tokio::test]
async fn frames_without_an_accepted_price_value_keep_slow_retry() {
    let mut served = Served::start(Provider::Coinbase).await;
    served.frames(
        std::iter::once(r#"{"type":"subscriptions","channels":[{"name":"matches","product_ids":["BTC-USD"]},{"name":"heartbeat","product_ids":["BTC-USD"]}]}"#.to_owned())
            .chain((0..34).map(|_| coinbase_heartbeat(1))),
    )
    .await;
    assert!(served.stop().await.1);
    // One accepted BRTI value, then 31 s of index-list heartbeats ending with an absent reading,
    // which would complete the interval if it were credited.
    let mut served = Served::start(Provider::Kalshi).await;
    served
        .frames([
            r#"{"type":"subscribed","msg":{"sid":3,"channel":"cfbenchmarks_value"}}"#.to_owned(),
            brti_index_list(1, true),
            r#"{"type":"cfbenchmarks_value","sid":3,"seq":2,"msg":{"index_id":"BRTI","data":"{\"id\":\"BRTI\",\"time\":1,\"value\":\"68000.12\"}"}}"#.to_owned(),
        ])
        .await;
    for seq in 3..34 {
        step_clock(Duration::from_secs(1)).await;
        served.frame(brti_index_list(seq, seq != 33)).await;
    }
    assert!(served.stop().await.1);
}

#[tokio::test(start_paused = true)]
async fn only_frames_with_an_accepted_price_value_are_credited() {
    use metten_engine::sources::Connection;
    let mut worker = SourceWorker::prepare(
        &all_source_strategy(),
        &source_markets(),
        memory::Memory::default(),
    )
    .unwrap();
    worker
        .connection(Provider::Kalshi, worker.tokens()[0], Connection::Open, 0)
        .unwrap();
    let fence = Fence::new();
    let retry = Arc::new(std::sync::Mutex::new(budget::Retry::new(1)));
    for _ in 0..5 {
        retry.lock().unwrap().delay(Failure::Transport);
    }
    let subscribed = br#"{"type":"subscribed","msg":{"sid":1,"channel":"orderbook_delta"}}"#;
    let priced = book_frame(1, "KXBTC15M-0", r#"[["0.36","1"]]"#, r#"[["0.64","1"]]"#);
    // An empty book still sends value-less updates that expire the initialized sides.
    let empty = book_frame(2, "KXBTC15M-0", "[]", "[]");
    let repriced = book_frame(3, "KXBTC15M-0", r#"[["0.40","1"]]"#, r#"[["0.60","1"]]"#);
    // Frames 30 s apart: crediting the acknowledgment or the empty book would clear slow retry one frame early.
    for (seq, bytes, slow) in [
        (0, subscribed.as_slice(), true),
        (1, priced.as_bytes(), true),
        (2, empty.as_bytes(), true),
        (3, repriced.as_bytes(), false),
    ] {
        // The acknowledgment follows the last clear by 1 s, so the strict comparison cannot hide its credit.
        let step = if seq == 0 { 1 } else { 30 };
        tokio::time::advance(Duration::from_secs(step)).await;
        let mut item = Intake::new(
            Provider::Kalshi,
            &fence,
            worker.memory.copy(bytes).unwrap(),
            Instant::now(),
        );
        item.source_tokens = Some(worker.tokens());
        item.receipt_ms = Some(seq * 30_000);
        item.retry = Some(retry.clone());
        worker.process(item, seq * 30_000, 0, |_| Ok(())).unwrap();
        assert_eq!(retry.lock().unwrap().slow(), slow, "frame {seq}");
    }
}

#[tokio::test]
async fn session_parent_stop_cancels_wait_and_old_sessions_never_revive() {
    let parent = Fence::new();
    let old = parent.session().unwrap();
    let old_token = old.token();
    old.revoke();
    assert!(!old.current(old_token));
    let session = parent.session().unwrap();
    let fence = session.clone();
    let work = tokio::spawn(async move {
        fence
            .run(
                Instant::now() + SHUTDOWN,
                std::future::pending::<Result<(), Failure>>(),
            )
            .await
    });
    tokio::task::yield_now().await;
    parent.revoke();
    assert_eq!(work.await.unwrap(), Err(Failure::Stopped));
    assert!(!session.current(session.token()));
    assert!(parent.session().is_err());
}

#[tokio::test]
async fn owned_service_preserves_partial_receive_during_control_and_stops() {
    use futures_util::StreamExt;
    use tokio::io::AsyncWriteExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
        socket.get_mut().write_all(&[0x81, 2, b'{']).await.unwrap();
        assert!(socket.next().await.unwrap().unwrap().is_text());
        socket.get_mut().write_all(b"}").await.unwrap();
        assert!(
            socket
                .next()
                .await
                .is_none_or(|r| r.is_err() || r.unwrap().is_close())
        );
    });
    let parent = Fence::new();
    let fence = parent.session().unwrap();
    let connection = transport::local_connection(address, Provider::Coinbase, fence.clone()).await;
    let transport = Arc::new(transport::Transport::new(Environment::Demo).unwrap());
    let (tx, mut rx) = mpsc::channel(1);
    let (intake, mut received) = intake();
    let (signal, stop) = watch::channel(false);
    let strategy = metten_engine::strategy::ValidatedStrategy::parse(include_str!(
        "../../../../examples/learning.json"
    ))
    .unwrap();
    let source = metten_engine::sources::SourceState::new(&strategy, &[], &[], &[]).unwrap();
    let tokens = metten_engine::sources::STREAMS.map(|s| source.token(s));
    let running = transport.clone();
    let task = tokio::spawn(async move {
        running
            .serve(connection, &mut rx, intake, tokens, stop, None)
            .await
    });
    tx.send(Control::Coinbase { subscribe: true })
        .await
        .unwrap();
    let item = tokio::time::timeout(SHUTDOWN, received.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(item.bytes.as_slice(), b"{}");
    assert!(fence.current(fence.token()));
    signal.send_replace(true);
    assert_eq!(task.await.unwrap(), Err(Failure::Stopped));
    peer.await.unwrap();
    assert!(!fence.current(fence.token()));
}

/// The learning strategy behind the real Kalshi book decoder and source worker, subscribed.
struct LearningSeam {
    worker: SourceWorker,
    evaluator: metten_engine::strategy::Evaluator,
    fence: Fence,
    memory: memory::Memory,
    market: metten_engine::strategy::MarketDescriptor,
}
fn complete_learning(
    e: &mut metten_engine::strategy::Evaluator,
    effect: metten_engine::sources::SourceEffect,
) -> metten_engine::strategy::Decision {
    use metten_engine::strategy::*;
    e.begin(effect.batch).unwrap();
    loop {
        let range = PriceRange {
            minimum: Decimal::parse("1").unwrap(),
            maximum: Decimal::parse("99").unwrap(),
        };
        let objective = ObjectiveView {
            market_id: "KXBTC15M-M".into(),
            requested_quantity: 1,
            confirmed_quantity: 0,
            locked_side: None,
            attempt_state: AttemptState::None,
            safeguards: Safeguards {
                allowed: true,
                yes: range.clone(),
                no: range,
            },
            position: None,
        };
        match e.process_slice(SliceControl::Continue, Some(objective)) {
            SliceResult::Pending { .. } => (),
            SliceResult::Complete(d) => return d,
            other => panic!("{other:?}"),
        }
    }
}
impl LearningSeam {
    fn new() -> Self {
        use metten_engine::{sources::*, strategy::*};
        let strategy =
            ValidatedStrategy::parse(include_str!("../../../../examples/learning.json")).unwrap();
        let market = MarketDescriptor {
            series_id: "KXBTC15M".into(),
            market_id: "KXBTC15M-M".into(),
            contract_id: "contract-m".into(),
            open_ms: 1,
            close_ms: 900001,
        };
        let mut bindings = Vec::new();
        for r in strategy.source_requirements() {
            let sides = match r.side {
                Some(SourceSide::Selected) => vec![Side::Yes, Side::No],
                Some(SourceSide::Fixed(s)) => vec![s],
                None => panic!("ask fixture"),
            };
            for side in sides {
                bindings.push(BindingDescriptor {
                    binding_id: bindings.len() as u32 + 1,
                    input_id: r.input_id.clone(),
                    scope: BindingScope::Contract {
                        market_id: market.market_id.clone(),
                        contract_id: market.contract_id.clone(),
                        side,
                    },
                })
            }
        }
        let caps: Vec<_> = bindings
            .iter()
            .map(|b| {
                (
                    b.binding_id,
                    Capabilities {
                        current: None,
                        observations: None,
                        history: None,
                    },
                )
            })
            .collect();
        let source =
            SourceState::new(&strategy, std::slice::from_ref(&market), &bindings, &caps).unwrap();
        let mut evaluator = Evaluator::new(
            strategy,
            RunContext {
                strategy_version: "learning".into(),
                run_id: "controlled".into(),
                go_time: "2026-11-16T00:00:00Z".into(),
                series_id: "KXBTC15M".into(),
                markets: vec![market.clone()],
                bindings,
            },
        )
        .unwrap();
        let memory = memory::Memory::default();
        let mut worker = SourceWorker::new(source, memory.clone()).unwrap();
        worker.lease = Some(1_000_000);
        let connection = worker
            .connection(
                super::Provider::Kalshi,
                worker.state.token(Stream::Book),
                Connection::Open,
                0,
            )
            .unwrap();
        complete_learning(&mut evaluator, connection);
        let fence = Fence::new();
        let mut ack = Intake::new(
            super::Provider::Kalshi,
            &fence,
            memory
                .copy(br#"{"type":"subscribed","msg":{"sid":1,"channel":"orderbook_delta"}}"#)
                .unwrap(),
            Instant::now(),
        );
        ack.source_tokens = Some(worker.tokens());
        ack.receipt_ms = Some(0);
        worker
            .process(
                ack,
                0,
                evaluator.snapshot().evaluated_through_ms,
                |effect| {
                    complete_learning(&mut evaluator, effect);
                    Ok(())
                },
            )
            .unwrap();
        Self {
            worker,
            evaluator,
            fence,
            memory,
            market,
        }
    }
    /// One real orderbook snapshot frame: best YES and NO bids in dollars.
    fn feed(
        &mut self,
        seq: u64,
        at: u64,
        yes: &str,
        no: &str,
    ) -> metten_engine::strategy::Decision {
        let bytes = format!(
            r#"{{"type":"orderbook_snapshot","sid":1,"seq":{seq},"msg":{{"market_ticker":"KXBTC15M-M","yes_dollars_fp":[["{yes}","2"]],"no_dollars_fp":[["{no}","3"]]}}}}"#
        );
        let mut item = Intake::new(
            super::Provider::Kalshi,
            &self.fence,
            self.memory.copy(bytes.as_bytes()).unwrap(),
            Instant::now(),
        );
        item.source_tokens = Some(self.worker.tokens());
        item.receipt_ms = Some(at);
        let evaluator = &mut self.evaluator;
        let mut result = None;
        self.worker
            .process(
                item,
                at,
                evaluator.snapshot().evaluated_through_ms,
                |effect| {
                    result = Some(complete_learning(evaluator, effect));
                    Ok(())
                },
            )
            .unwrap();
        result.unwrap()
    }
    fn apply(
        &mut self,
        at: u64,
        event: metten_engine::sources::SourceEvent,
    ) -> metten_engine::strategy::Decision {
        let effect = self.worker.state.apply(source_envelope(at, event)).unwrap();
        complete_learning(&mut self.evaluator, effect)
    }
    /// Verifies the market's metadata and enters it at its exact opening.
    fn enter(&mut self) -> metten_engine::strategy::Decision {
        use metten_engine::sources::{SourceEvent, Stream};
        let market_id = self.market.market_id.clone();
        self.apply(
            0,
            SourceEvent::Metadata {
                token: self.worker.state.token(Stream::Metadata),
                market_id: market_id.clone(),
                verified: true,
            },
        );
        self.apply(1, SourceEvent::Boundary { market_id })
    }
}

#[test]
fn real_book_decoder_drives_learning_strategy_without_changing_its_rules() {
    use metten_engine::strategy::*;
    let mut seam = LearningSeam::new();
    seam.feed(1, 0, "0.36", "0.64");
    let first = seam.enter();
    assert!(first.checkpoints.contains_key("early_side_checkpoint"));
    let later = seam.feed(2, 60001, "0.75", "0.25");
    assert_eq!(
        later.checkpoints["early_side_checkpoint"].side,
        Some(Side::Yes)
    );
    assert!(
        later
            .leaves
            .iter()
            .any(|l| l.option_id == "opposite_side_first" && l.eligible)
    );
    assert_eq!(later.candidate.as_ref().unwrap().side, Side::No);
    let old = seam.worker.tokens();
    seam.fence.revoke();
    let mut stale = Intake::new(
        super::Provider::Kalshi,
        &seam.fence,
        seam.memory.copy(b"{}").unwrap(),
        Instant::now(),
    );
    stale.source_tokens = Some(old);
    assert_eq!(
        seam.worker.process(
            stale,
            60002,
            seam.evaluator.snapshot().evaluated_through_ms,
            |_| Ok(())
        ),
        Err(Failure::Stopped)
    );
}

#[test]
fn decoder_burst_latches_a_transient_crossing_and_kalshi_loss_blocks_the_candidate() {
    use metten_engine::{sources::*, strategy::*};
    for lost in [false, true] {
        let mut seam = LearningSeam::new();
        // YES ask 0.45: no checkpoint at entry.
        seam.feed(1, 0, "0.45", "0.55");
        assert!(
            !seam
                .enter()
                .checkpoints
                .contains_key("early_side_checkpoint")
        );
        // Three frames in one millisecond; only the middle one has a YES ask below 0.40.
        seam.feed(2, 30000, "0.45", "0.55");
        let crossing = seam.feed(3, 30000, "0.36", "0.64");
        let burst = seam.feed(4, 30000, "0.75", "0.25");
        let latch = &burst.checkpoints["early_side_checkpoint"];
        assert_eq!(latch.side, Some(Side::Yes));
        assert_eq!(
            (latch.at_ms, latch.transaction),
            (
                30000,
                crossing.checkpoints["early_side_checkpoint"].transaction
            )
        );
        if lost {
            let token = seam.worker.state.token(Stream::Book);
            let effect = seam
                .worker
                .connection(
                    super::Provider::Kalshi,
                    token,
                    Connection::Disconnected,
                    40000,
                )
                .unwrap();
            complete_learning(&mut seam.evaluator, effect);
        }
        // In the purchase window the last NO ask (0.25) qualifies only if the feed survived.
        let decision = seam.apply(60001, SourceEvent::Advance);
        assert_eq!(
            decision.checkpoints["early_side_checkpoint"].side,
            Some(Side::Yes)
        );
        assert_eq!(
            decision.candidate.map(|c| c.side),
            (!lost).then_some(Side::No)
        );
    }
}

#[tokio::test]
async fn fixed_provider_task_and_owned_source_worker_publish_only_verified_values() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
        let subscription = socket.next().await.unwrap().unwrap().into_text().unwrap();
        assert!(subscription.contains("BTC-USD"));
        socket.send(Message::Text(r#"{"type":"last_match","product_id":"BTC-USD","trade_id":10,"price":"68000.12","time":"2026-11-16T00:00:00Z"}"#.into())).await.unwrap();
        assert!(
            socket
                .next()
                .await
                .is_none_or(|m| m.is_err() || m.unwrap().is_close())
        );
    });
    let strategy=metten_engine::strategy::ValidatedStrategy::parse(r#"{"format":2,"name":"Source task","inputs":[{"id":"spot","source":"coinbase","instrument":"btc_usd","field":"last_trade","unit":"usd_per_btc"}],"purchase_options":[{"id":"show","side":{"type":"fixed","side":"yes"},"when":{"type":"compare","left":{"reference":"spot"},"comparison":"greater_than","right":{"value":"1","unit":"usd_per_btc"}}}]}"#).unwrap();
    let transport = Arc::new(transport::Transport::controlled(address));
    let worker = SourceWorker::prepare(&strategy, &[], transport.memory().clone()).unwrap();
    let mut owner = Coordinator::new();
    let mut handle = owner.start_sources(worker).unwrap();
    owner
        .start_provider(Provider::Coinbase, transport.clone(), &mut handle, None)
        .unwrap();
    tokio::time::timeout(SHUTDOWN, async {
        loop {
            let received = handle
                .latest
                .borrow()
                .as_ref()
                .and_then(|v| v.snapshot().ok())
                .is_some_and(|v| {
                    v.bindings.iter().any(|b| {
                        b.value.is_some_and(|v| v.millionths() == 68000120000) && !b.usable
                    })
                });
            if received {
                break;
            }
            handle.latest.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert_eq!(transport.attempts(Provider::Coinbase).unwrap(), [0, 1, 1]);
    owner.shutdown(Instant::now() + SHUTDOWN).await.unwrap();
    assert!(owner.finished());
    peer.await.unwrap();
}

pub(super) fn all_source_strategy() -> metten_engine::strategy::ValidatedStrategy {
    use serde_json::json;
    let mut learning: serde_json::Value =
        serde_json::from_str(include_str!("../../../../examples/learning.json")).unwrap();
    let inputs = learning["inputs"].as_array_mut().unwrap();
    for (id, source, field) in [
        ("trade", "kalshi", "last_trade"),
        ("index", "brti", "index_value"),
        ("coin", "coinbase", "last_trade"),
        ("krak", "kraken", "last_trade"),
    ] {
        let mut input = json!({"id":id,"source":source,"instrument":"btc_usd","field":field,"unit":"usd_per_btc"});
        if source == "kalshi" {
            input["instrument"] = json!("current_contract");
            input["unit"] = json!("contract_cents");
            input["side"] = json!("selected_side");
        }
        inputs.push(input);
    }
    metten_engine::strategy::ValidatedStrategy::parse(&learning.to_string()).unwrap()
}
pub(super) fn source_markets() -> Vec<metten_engine::strategy::MarketDescriptor> {
    [0, 900000]
        .into_iter()
        .enumerate()
        .map(|(i, open)| metten_engine::strategy::MarketDescriptor {
            series_id: "KXBTC15M".into(),
            market_id: format!("KXBTC15M-{i}"),
            contract_id: format!("contract-{i}"),
            open_ms: open,
            close_ms: open + 900000,
        })
        .collect()
}
fn feed_source(
    worker: &mut SourceWorker,
    fence: &Fence,
    provider: Provider,
    bytes: &[u8],
    at: u64,
    tokens: Option<[metten_engine::sources::StreamToken; 6]>,
) -> Result<(), Failure> {
    let mut item = Intake::new(
        provider,
        fence,
        worker.memory.copy(bytes).unwrap(),
        Instant::now(),
    );
    item.source_tokens = Some(tokens.unwrap_or_else(|| worker.tokens()));
    item.receipt_ms = Some(at);
    worker.process(item, at, 0, |_| Ok(()))
}
fn book_frame(seq: u64, ticker: &str, yes: &str, no: &str) -> String {
    format!(
        r#"{{"type":"orderbook_snapshot","sid":1,"seq":{seq},"msg":{{"market_ticker":"{ticker}","yes_dollars_fp":{yes},"no_dollars_fp":{no}}}}}"#
    )
}
#[test]
fn empty_book_expires_old_side_without_poisoning_following_reconstruction() {
    use metten_engine::sources::*;
    let mut worker = SourceWorker::prepare(
        &all_source_strategy(),
        &source_markets(),
        memory::Memory::default(),
    )
    .unwrap();
    worker
        .connection(
            super::Provider::Kalshi,
            worker.tokens()[0],
            Connection::Open,
            0,
        )
        .unwrap();
    let fence = Fence::new();
    feed_source(
        &mut worker,
        &fence,
        super::Provider::Kalshi,
        br#"{"type":"subscribed","msg":{"sid":1,"channel":"orderbook_delta"}}"#,
        0,
        None,
    )
    .unwrap();
    for (seq, yes, no) in [
        (1, r#"[["0.36","1"]]"#, r#"[["0.64","1"]]"#),
        (2, "[]", "[]"),
        (3, r#"[["0.40","1"]]"#, r#"[["0.60","1"]]"#),
    ] {
        let tokens = worker.tokens();
        let old = worker.snapshot(seq).unwrap();
        feed_source(
            &mut worker,
            &fence,
            super::Provider::Kalshi,
            book_frame(seq, "KXBTC15M-0", yes, no).as_bytes(),
            seq,
            None,
        )
        .unwrap();
        let view = worker.state.snapshot(seq).unwrap();
        let asks:Vec<_>=view.bindings.iter().filter(|b|b.requirement.field=="buyable_ask" && matches!(&b.binding.scope,metten_engine::strategy::BindingScope::Contract {market_id,..} if market_id=="KXBTC15M-0")).collect();
        assert!(asks.iter().all(|b| b.initialized == (seq != 2)));
        assert_eq!(
            worker.tokens(),
            tokens,
            "empty liquidity must not strand the subscription token"
        );
        if seq == 2 {
            assert!(!old.stream_current(Stream::Book));
            assert!(asks.iter().all(|b| b.value.is_none() && !b.usable));
        }
    }
}
#[test]
fn shared_book_gap_revokes_both_and_stale_completion_cannot_restore_either_or_brti() {
    use metten_engine::sources::{Connection, Stream};
    let mut worker = SourceWorker::prepare(
        &all_source_strategy(),
        &source_markets(),
        memory::Memory::default(),
    )
    .unwrap();
    worker
        .connection(Provider::Kalshi, worker.tokens()[0], Connection::Open, 0)
        .unwrap();
    let fence = Fence::new();
    for (sid, channel) in [(1, "orderbook_delta"), (2, "cfbenchmarks_value")] {
        feed_source(
            &mut worker,
            &fence,
            Provider::Kalshi,
            format!(r#"{{"type":"subscribed","msg":{{"sid":{sid},"channel":"{channel}"}}}}"#)
                .as_bytes(),
            0,
            None,
        )
        .unwrap();
    }
    feed_source(
        &mut worker,
        &fence,
        Provider::Kalshi,
        br#"{"type":"cfbenchmarks_value_indexlist","sid":2,"seq":1,"msg":{"index_ids":["BRTI"]}}"#,
        0,
        None,
    )
    .unwrap();
    feed_source(&mut worker,&fence,Provider::Kalshi,br#"{"type":"cfbenchmarks_value","sid":2,"seq":2,"msg":{"index_id":"BRTI","data":"{\"id\":\"BRTI\",\"time\":1,\"value\":\"68000.12\"}"}}"#,0,None).unwrap();
    for (seq, ticker) in [(1, "KXBTC15M-0"), (2, "KXBTC15M-1")] {
        feed_source(
            &mut worker,
            &fence,
            Provider::Kalshi,
            book_frame(seq, ticker, r#"[["0.36","1"]]"#, r#"[["0.64","1"]]"#).as_bytes(),
            0,
            None,
        )
        .unwrap();
    }
    let before = worker.snapshot(0).unwrap();
    let old = worker.tokens();
    feed_source(
        &mut worker,
        &fence,
        Provider::Kalshi,
        book_frame(4, "KXBTC15M-0", "[]", "[]").as_bytes(),
        1,
        None,
    )
    .unwrap();
    assert!(!before.stream_current(Stream::Book));
    assert!(before.stream_current(Stream::Brti));
    assert!(fence.current(fence.token()));
    assert_eq!(
        worker.tokens()[Stream::Brti as usize],
        old[Stream::Brti as usize]
    );
    assert_eq!(
        feed_source(
            &mut worker,
            &fence,
            Provider::Kalshi,
            book_frame(5, "KXBTC15M-0", "[]", "[]").as_bytes(),
            1,
            Some(old)
        ),
        Err(Failure::Stopped)
    );
    for (seq, ticker) in [(6, "KXBTC15M-0"), (7, "KXBTC15M-1")] {
        feed_source(
            &mut worker,
            &fence,
            Provider::Kalshi,
            book_frame(seq, ticker, r#"[["0.36","1"]]"#, r#"[["0.64","1"]]"#).as_bytes(),
            2,
            None,
        )
        .unwrap();
        let initialized: Vec<_> = worker
            .state
            .snapshot(2)
            .unwrap()
            .bindings
            .into_iter()
            .filter(|b| b.requirement.field == "buyable_ask")
            .collect();
        assert_eq!(
            initialized.iter().filter(|b| b.initialized).count(),
            if seq == 6 { 2 } else { 4 }
        );
        assert!(initialized.iter().all(|b| !b.usable));
    }
    let before_bad = worker.snapshot(2).unwrap();
    assert_eq!(feed_source(&mut worker,&fence,Provider::Kalshi,br#"{"type":"cfbenchmarks_value","sid":2,"seq":3,"msg":{"index_id":"BRTI","data":"{\"id\":\"ETHUSD_RTI\",\"time\":2,\"value\":\"1\"}"}}"#,3,None),Err(Failure::Protocol));
    assert!(fence.current(fence.token()));
    assert!(before_bad.stream_current(Stream::Book));
    assert!(!before_bad.stream_current(Stream::Brti));
    // An observed unsubscribe completion belongs to the same subscription sequence.
    feed_source(
        &mut worker,
        &fence,
        Provider::Kalshi,
        br#"{"type":"unsubscribed","id":1,"sid":2,"seq":4}"#,
        3,
        None,
    )
    .unwrap();
    let old = worker.snapshot(3).unwrap();
    assert!(
        old.wire_snapshot(3)["bindings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|b| b["source"] == "brti")
            .all(|b| b["reason"] == "invalid_value")
    );
    assert_eq!(
        feed_source(&mut worker, &fence, Provider::Kalshi, b"{", 4, None),
        Err(Failure::Protocol)
    );
    assert!(!old.stream_current(Stream::Brti));
    assert!(!fence.current(fence.token()));
}

#[tokio::test]
async fn discovery_uses_six_then_four_fixed_gets_and_worker_rejects_obsolete_parse() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let transport = transport::Transport::controlled(listener.local_addr().unwrap());
    let row = |id: &str, open: &str, close: &str| {
        format!(
            r#"{{"ticker":"KXBTC15M-{id}","event_ticker":"KXBTC15M-E","open_time":"1970-01-01T{open}Z","close_time":"1970-01-01T{close}Z","status":"active"}}"#
        )
    };
    let m = row("M", "00:00:00", "00:15:00");
    let n = row("N", "00:15:00", "00:30:00");
    let page1 = format!(r#"{{"markets":[{m}],"cursor":"opaque+/="}}"#);
    let page2 = format!(r#"{{"markets":[{n}],"cursor":""}}"#);
    let detail_m = format!(r#"{{"market":{m}}}"#);
    let detail_n = format!(r#"{{"market":{n}}}"#);
    let peer = tokio::spawn(async move {
        let mut paths = Vec::new();
        for body in [
            r#"{"exchange_active":true}"#.to_owned(),
            r#"{"series":{"ticker":"KXBTC15M"}}"#.to_owned(),
            page1.clone(),
            page2.clone(),
            detail_m.clone(),
            detail_n.clone(),
            page1,
            page2,
            detail_m,
            detail_n,
        ] {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let mut chunk = [0; 1024];
            while !request.ends_with(b"\r\n\r\n") {
                let n = socket.read(&mut chunk).await.unwrap();
                assert!(n > 0);
                request.extend_from_slice(&chunk[..n]);
                assert!(request.len() < 8192);
            }
            let path = std::str::from_utf8(&request)
                .unwrap()
                .lines()
                .next()
                .unwrap()
                .split_whitespace()
                .nth(1)
                .unwrap()
                .to_owned();
            paths.push(path);
            socket
                .write_all(
                    format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .as_bytes(),
                )
                .await
                .unwrap();
        }
        paths
    });
    let worker =
        SourceWorker::prepare(&all_source_strategy(), &[], transport.memory().clone()).unwrap();
    let mut owner = Coordinator::new();
    let mut handle = owner.start_sources(worker).unwrap();
    while handle.latest.borrow().is_none() {
        handle.latest.changed().await.unwrap();
    }
    let token = handle
        .latest
        .borrow()
        .as_ref()
        .unwrap()
        .snapshot()
        .unwrap()
        .streams
        .iter()
        .find(|(s, _, _)| *s == metten_engine::sources::Stream::Metadata)
        .unwrap()
        .2;
    let (_stop, mut stop) = watch::channel(false);
    let fence = Fence::new();
    for startup in [true, false] {
        let result = tokio::time::timeout(
            Duration::from_secs(12),
            discovery::pair(
                &transport,
                &mut stop,
                &fence,
                1,
                0,
                startup,
                &handle.command,
                token,
            ),
        )
        .await
        .unwrap()
        .unwrap()
        .unwrap();
        assert_eq!(result.markets.len(), 2);
        assert_eq!(result.markets[1].open_ms, 900000);
    }
    assert_eq!(transport.attempts(Provider::Kalshi).unwrap(), [10, 0, 0]);
    let paths = peer.await.unwrap();
    assert_eq!(paths.len(), 10);
    assert!(paths[3].ends_with("cursor=opaque%2B%2F%3D"));
    assert_eq!(&paths[2..6], &paths[6..10]);
    handle.schedule.send_replace(Some(ScheduleLoss {
        epoch: Some(0),
        reason: metten_engine::sources::Unavailable::MetadataChanged,
        terminal: false,
    }));
    tokio::time::timeout(SHUTDOWN, async {
        loop {
            let changed = handle
                .latest
                .borrow()
                .as_ref()
                .and_then(|v| v.snapshot().ok())
                .is_some_and(|v| {
                    v.streams.iter().any(|(s, _, t)| {
                        *s == metten_engine::sources::Stream::Metadata && *t != token
                    })
                });
            if changed {
                break;
            }
            handle.latest.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    let (reply, receive) = tokio::sync::oneshot::channel();
    handle
        .command
        .send(SourceCommand::Metadata {
            route: Route::Series(Default::default()),
            bytes: transport
                .memory()
                .copy(br#"{"series":{"ticker":"KXBTC15M"}}"#)
                .unwrap(),
            epoch: 0,
            now: 1,
            token,
            reply,
        })
        .await
        .unwrap();
    assert!(matches!(receive.await.unwrap(), Err(Failure::Stopped)));
    owner.shutdown(Instant::now() + SHUTDOWN).await.unwrap();
    assert!(owner.finished());
}

#[tokio::test]
async fn three_owned_provider_tasks_send_seven_initial_controls_without_extra_connections() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let transport = Arc::new(transport::Transport::controlled(
        listener.local_addr().unwrap(),
    ));
    let (log, mut logs) = mpsc::channel(8);
    let peer = tokio::spawn(async move {
        let mut children = tokio::task::JoinSet::new();
        for _ in 0..4 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let log = log.clone();
            children.spawn(async move {
                let mut peek=[0;4096];let n=socket.peek(&mut peek).await.unwrap();
                if !std::str::from_utf8(&peek[..n]).unwrap().starts_with("GET /trade-api/ws/v2 ") {
                    use tokio::io::AsyncWriteExt;
                    socket.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}").await.unwrap();
                    return;
                }
                let mut socket=tokio_tungstenite::accept_async(socket).await.unwrap();
                while let Some(Ok(Message::Text(text)))=socket.next().await {
                    let value:serde_json::Value=serde_json::from_str(&text).unwrap();
                    log.send(value.clone()).await.unwrap();
                    if value["cmd"]=="subscribe" {
                        let channel=value["params"]["channels"][0].as_str().unwrap();
                        let sid=match channel {"orderbook_delta"=>1,"trade"=>2,"cfbenchmarks_value"=>3,"market_lifecycle_v2"=>4,_=>panic!("unexpected channel")};
                        socket.send(Message::Text(format!(r#"{{"type":"subscribed","msg":{{"sid":{sid},"channel":"{channel}"}}}}"#).into())).await.unwrap();
                    }
                }
            });
        }
        while let Some(result) = children.join_next().await {
            result.unwrap();
        }
        assert!(
            tokio::time::timeout(Duration::from_millis(20), listener.accept())
                .await
                .is_err()
        );
    });
    let worker = SourceWorker::prepare(
        &all_source_strategy(),
        &source_markets(),
        transport.memory().clone(),
    )
    .unwrap();
    let mut owner = Coordinator::new();
    let mut handle = owner.start_sources(worker).unwrap();
    for provider in [Provider::Kalshi, Provider::Coinbase, Provider::Kraken] {
        owner
            .start_provider(
                provider,
                transport.clone(),
                &mut handle,
                if provider == Provider::Kalshi {
                    Some(("synthetic".into(), signing::Key::parse(&ed_pem()).unwrap()))
                } else {
                    None
                },
            )
            .unwrap();
    }
    let controls = tokio::time::timeout(Duration::from_secs(5), async {
        let mut values = Vec::new();
        for _ in 0..7 {
            values.push(logs.recv().await.unwrap());
        }
        values
    })
    .await
    .unwrap();
    assert_eq!(
        controls.iter().filter(|c| c["cmd"] == "subscribe").count(),
        4
    );
    assert_eq!(
        controls
            .iter()
            .filter(|c| c["params"]["action"] == "indexlist")
            .count(),
        1,
        "controls: {controls:?}"
    );
    assert_eq!(
        controls.iter().filter(|c| c["type"] == "subscribe").count(),
        1
    );
    assert_eq!(
        controls
            .iter()
            .filter(|c| c["method"] == "subscribe")
            .count(),
        1
    );
    for provider in [Provider::Kalshi, Provider::Coinbase, Provider::Kraken] {
        assert_eq!(transport.attempts(provider).unwrap()[1], 1);
    }
    owner.shutdown(Instant::now() + SHUTDOWN).await.unwrap();
    assert!(owner.finished());
    peer.await.unwrap();
}

/// Kalshi's weekly closure (issue #99): Kalshi ends a running subscription with its transient
/// channel error while the exchange is shut, then refuses the next subscribe the same way. Each
/// time the provider task drops that connection, waits, connects and subscribes again with the
/// key it already holds; nothing stays blocked for a person to clear, and the last connection's
/// book is current.
#[tokio::test]
async fn a_subscription_kalshi_ends_reconnects_and_subscribes_again() {
    use futures_util::{SinkExt, StreamExt};
    use metten_engine::sources::Stream;
    use tokio_tungstenite::tungstenite::Message;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let transport = Arc::new(transport::Transport::controlled(
        listener.local_addr().unwrap(),
    ));
    let (log, mut logs) = mpsc::channel(16);
    let peer = tokio::spawn(async move {
        let mut connection = 0;
        while let Ok((mut socket, _)) = listener.accept().await {
            let mut peek = [0; 4096];
            let n = socket.peek(&mut peek).await.unwrap();
            if !std::str::from_utf8(&peek[..n])
                .unwrap()
                .starts_with("GET /trade-api/ws/v2 ")
            {
                // The exchange is shut: market discovery waits and asks again.
                use tokio::io::AsyncWriteExt;
                let body = r#"{"exchange_active":false}"#;
                let _ = socket.write_all(format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).as_bytes()).await;
                continue;
            }
            connection += 1;
            let log = log.clone();
            tokio::spawn(async move {
                let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
                while let Some(Ok(Message::Text(text))) = socket.next().await {
                    let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                    if value["cmd"] != "subscribe" {
                        continue;
                    }
                    let at = Instant::now();
                    if connection == 2 {
                        let refusal = format!(
                            r#"{{"type":"error","id":{},"msg":{{"code":10,"msg":"Channel error"}}}}"#,
                            value["id"]
                        );
                        // The socket stays open: only the refusal can end this connection.
                        let _ = socket.send(Message::Text(refusal.into())).await;
                        log.send((connection, 0, at)).await.unwrap();
                        continue;
                    }
                    let channel = value["params"]["channels"][0].as_str().unwrap().to_owned();
                    let sid = match channel.as_str() {
                        "orderbook_delta" => 1,
                        "trade" => 2,
                        "cfbenchmarks_value" => 3,
                        "market_lifecycle_v2" => 4,
                        _ => panic!("unexpected channel"),
                    };
                    let mut frames = vec![format!(
                        r#"{{"type":"subscribed","msg":{{"sid":{sid},"channel":"{channel}"}}}}"#
                    )];
                    if connection == 1 && sid == 4 {
                        frames.push(r#"{"type":"error","sid":4,"seq":1,"msg":{"code":10,"msg":"Channel error"}}"#.into());
                        frames.push(r#"{"type":"unsubscribed","sid":4,"seq":2}"#.into());
                    }
                    if connection == 3 && sid == 1 {
                        frames.push(r#"{"type":"orderbook_snapshot","sid":1,"seq":1,"msg":{"market_ticker":"KXBTC15M-0","yes_dollars_fp":[["0.36","1"]],"no_dollars_fp":[["0.64","1"]]}}"#.into());
                    }
                    for frame in frames {
                        if socket.send(Message::Text(frame.into())).await.is_err() {
                            return;
                        }
                    }
                    log.send((connection, sid, at)).await.unwrap();
                }
            });
        }
    });
    let worker = SourceWorker::prepare(
        &all_source_strategy(),
        &source_markets(),
        transport.memory().clone(),
    )
    .unwrap();
    let mut owner = Coordinator::new();
    let mut handle = owner.start_sources(worker).unwrap();
    owner
        .start_provider(
            Provider::Kalshi,
            transport.clone(),
            &mut handle,
            Some(("synthetic".into(), signing::Key::parse(&ed_pem()).unwrap())),
        )
        .unwrap();
    // The third connection subscribes all four channels; each reconnect waits first.
    let subscribed = tokio::time::timeout(Duration::from_secs(45), async {
        let mut seen = Vec::new();
        while seen.iter().filter(|(c, _, _)| *c == 3).count() < 4 {
            seen.push(logs.recv().await.unwrap());
        }
        seen
    })
    .await
    .expect("no reconnect: the ended stream was left for a person to reconnect");
    let first = |connection: i32, sid: Option<i32>| {
        let found = subscribed
            .iter()
            .find(|(c, s, _)| *c == connection && sid.is_none_or(|sid| *s == sid));
        found.unwrap().2
    };
    let (ended, refused, again) = (first(1, Some(4)), first(2, None), first(3, None));
    assert!(
        refused - ended >= Duration::from_secs(5),
        "reconnect at once"
    );
    assert!(
        again - refused >= Duration::from_secs(5),
        "reconnect at once"
    );
    assert_eq!(transport.attempts(Provider::Kalshi).unwrap()[1], 3);
    let current = tokio::time::timeout(SHUTDOWN, async {
        loop {
            if handle.latest.borrow().as_ref().is_some_and(|view| {
                view.stream_current(Stream::Book)
                    && view.wire_snapshot(0)["bindings"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .any(|b| b["field"] == "buyable_ask" && b["value"] == "36")
            }) {
                break;
            }
            handle.latest.changed().await.unwrap();
        }
    })
    .await;
    let view = handle.latest.borrow().clone().unwrap();
    assert!(current.is_ok(), "{}", view.wire_snapshot(0));
    assert_eq!(view.wire_snapshot(0)["sources"][0]["connection"], "open");
    for stream in [Stream::Book, Stream::Trades, Stream::Brti, Stream::Metadata] {
        assert!(view.stream_current(stream), "{stream:?}");
    }
    assert!(owner.active(Provider::Kalshi));
    owner.shutdown(Instant::now() + SHUTDOWN).await.unwrap();
    peer.abort();
}

#[tokio::test]
async fn unpolled_owned_service_drop_revokes_its_session_and_releases_the_socket() {
    use futures_util::StreamExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let peer = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
        assert!(socket.next().await.is_none_or(|m| m.is_err()));
    });
    let fence = Fence::new();
    let connection = transport::local_connection(address, Provider::Coinbase, fence.clone()).await;
    let transport = transport::Transport::new(Environment::Demo).unwrap();
    let (_tx, mut controls) = mpsc::channel(1);
    let (tx, _) = intake();
    let (_stop, stop) = watch::channel(false);
    let source =
        SourceWorker::prepare(&all_source_strategy(), &[], transport.memory().clone()).unwrap();
    let future = transport.serve(connection, &mut controls, tx, source.tokens(), stop, None);
    drop(future);
    assert!(!fence.current(fence.token()));
    tokio::time::timeout(SHUTDOWN, peer).await.unwrap().unwrap();
}

#[tokio::test]
async fn explicit_recovery_reuses_owned_control_receiver_only_after_join() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let transport = Arc::new(transport::Transport::controlled(
        listener.local_addr().unwrap(),
    ));
    let peer = tokio::spawn(async move {
        for id in [10, 11] {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
            assert!(socket.next().await.unwrap().unwrap().is_text());
            socket.send(Message::Text(format!(r#"{{"type":"last_match","product_id":"BTC-USD","trade_id":{id},"price":"68000.{id}","time":"t"}}"#).into())).await.unwrap();
            let _ = socket.next().await;
        }
    });
    let mut owner = Coordinator::new();
    let worker =
        SourceWorker::prepare(&all_source_strategy(), &[], transport.memory().clone()).unwrap();
    let mut handle = owner.start_sources(worker).unwrap();
    for id in [10, 11] {
        owner
            .start_provider(Provider::Coinbase, transport.clone(), &mut handle, None)
            .unwrap();
        tokio::time::timeout(SHUTDOWN, async {
            loop {
                let ready = handle
                    .latest
                    .borrow()
                    .as_ref()
                    .and_then(|v| v.snapshot().ok())
                    .is_some_and(|s| {
                        s.bindings.iter().any(|b| {
                            b.provider_identity.as_deref()
                                == Some(if id == 10 { "10" } else { "11" })
                                && b.initialized
                        })
                    });
                if ready {
                    break;
                }
                handle.latest.changed().await.unwrap();
            }
        })
        .await
        .unwrap();
        let old = handle.latest.borrow().clone().unwrap();
        owner
            .stop_provider(Provider::Coinbase, Instant::now() + SHUTDOWN)
            .await
            .unwrap();
        assert!(!old.stream_current(metten_engine::sources::Stream::Coinbase));
        owner.recover_provider(Provider::Coinbase, false).unwrap();
    }
    assert_eq!(transport.attempts(Provider::Coinbase).unwrap(), [0, 2, 2]);
    owner.shutdown(Instant::now() + SHUTDOWN).await.unwrap();
    peer.await.unwrap();
}

#[test]
fn repeated_native_rollover_retains_two_books_and_reuses_shared_subscription() {
    check_native_rollover(0);
}

#[test]
fn prepared_rollover_crosses_opening_between_worker_ticks_once_at_scheduled_time() {
    for delay in [1, 2, 5] {
        check_native_rollover(delay);
    }
}

#[test]
fn missed_opening_never_backdates_late_readiness_or_revoked_preparation() {
    use metten_engine::{sources::*, strategy::EvidenceChange};
    for rebuild in [false, true] {
        let (mut worker, fence) = prepared_rollover_worker();
        worker.advance(899999, |_| Ok(())).unwrap();
        worker
            .state
            .invalidate(Scope::Market, Unavailable::MetadataChanged, 899999, None)
            .unwrap();
        if rebuild {
            worker
                .install_markets(
                    &source_markets()[1..],
                    worker.tokens()[Stream::Metadata as usize],
                    900001,
                    |_| Ok(()),
                )
                .unwrap();
            feed_source(
                &mut worker,
                &fence,
                super::Provider::Kalshi,
                book_frame(3, "KXBTC15M-1", r#"[["0.36","1"]]"#, r#"[["0.64","1"]]"#).as_bytes(),
                900001,
                None,
            )
            .unwrap();
        }
        let mut entries = 0;
        worker
            .advance(900002, |effect| {
                entries += effect
                    .batch
                    .transactions
                    .iter()
                    .flat_map(|t| &t.changes)
                    .filter(|c| matches!(c, EvidenceChange::MarketBoundary { .. }))
                    .count();
                Ok(())
            })
            .unwrap();
        assert_eq!(entries, 0);
        let view = worker.state.snapshot(900002).unwrap();
        assert_eq!(
            view.current_market.as_deref(),
            rebuild.then_some("KXBTC15M-1")
        );
        assert_eq!(view.markets[0].preparation == Preparation::Ready, rebuild);
    }
}

fn prepared_rollover_worker() -> (SourceWorker, Fence) {
    use metten_engine::{sources::*, strategy::*};
    let strategy =
        ValidatedStrategy::parse(include_str!("../../../../examples/learning.json")).unwrap();
    let memory = memory::Memory::default();
    let prepared = SourceWorker::prepare(&strategy, &source_markets(), memory.clone()).unwrap();
    let bindings: Vec<_> = prepared
        .state
        .snapshot(0)
        .unwrap()
        .bindings
        .into_iter()
        .map(|b| (*b.binding).clone())
        .collect();
    drop(prepared);
    let caps: Vec<_> = bindings
        .iter()
        .map(|b| {
            (
                b.binding_id,
                Capabilities {
                    current: None,
                    observations: None,
                    history: None,
                },
            )
        })
        .collect();
    let state = SourceState::new(&strategy, &source_markets(), &bindings, &caps).unwrap();
    let mut worker = SourceWorker::new(state, memory).unwrap();
    worker.lease = Some(10_000_000);
    let fence = Fence::new();
    worker
        .connection(
            super::Provider::Kalshi,
            worker.tokens()[0],
            Connection::Open,
            0,
        )
        .unwrap();
    feed_source(
        &mut worker,
        &fence,
        super::Provider::Kalshi,
        br#"{"type":"subscribed","msg":{"sid":1,"channel":"orderbook_delta"}}"#,
        0,
        None,
    )
    .unwrap();
    worker
        .install_markets(
            &source_markets(),
            worker.tokens()[Stream::Metadata as usize],
            0,
            |_| Ok(()),
        )
        .unwrap();
    for (seq, id) in [(1, 0), (2, 1)] {
        feed_source(
            &mut worker,
            &fence,
            super::Provider::Kalshi,
            book_frame(
                seq,
                &format!("KXBTC15M-{id}"),
                r#"[["0.36","1"]]"#,
                r#"[["0.64","1"]]"#,
            )
            .as_bytes(),
            0,
            None,
        )
        .unwrap();
    }
    (worker, fence)
}

fn check_native_rollover(delay: u64) {
    use metten_engine::{sources::*, strategy::*};
    let (mut worker, fence) = prepared_rollover_worker();
    let (controls, mut requests) = mpsc::channel(7);
    worker.controls[0] = Some(controls);
    let mut seq = 2;
    for id in 1..=3 {
        let opening = id * 900000;
        let at = opening + delay;
        worker.advance(opening - 1, |_| Ok(())).unwrap();
        let before = worker.tokens();
        let mut entries = 0;
        worker
            .advance(at, |effect| {
                if effect.batch.transactions.iter().any(|t| {
                    t.changes
                        .iter()
                        .any(|c| matches!(c, EvidenceChange::MarketBoundary { .. }))
                }) {
                    assert_eq!(effect.batch.target_ms, opening);
                    assert!(effect.batch.transactions.iter().all(|t| t.at_ms == opening));
                }
                entries += effect
                    .batch
                    .transactions
                    .iter()
                    .flat_map(|t| &t.changes)
                    .filter(|c| matches!(c, EvidenceChange::MarketBoundary { .. }))
                    .count();
                Ok(())
            })
            .unwrap();
        assert_eq!(entries, 1);
        assert_eq!(
            worker.state.snapshot(at).unwrap().current_market.as_deref(),
            Some(format!("KXBTC15M-{id}").as_str())
        );
        assert!(matches!(
            requests.try_recv().unwrap(),
            Control::KalshiBookUpdate {
                action: BookAction::Delete,
                ..
            }
        ));
        assert!(requests.try_recv().is_err());
        let next = MarketDescriptor {
            series_id: "KXBTC15M".into(),
            market_id: format!("KXBTC15M-{}", id + 1),
            contract_id: format!("contract-{}", id + 1),
            open_ms: (opening + 900000) as i64,
            close_ms: (opening + 1800000) as i64,
        };
        worker
            .install_markets(
                std::slice::from_ref(&next),
                worker.tokens()[Stream::Metadata as usize],
                at,
                |_| Ok(()),
            )
            .unwrap();
        assert!(matches!(
            requests.try_recv().unwrap(),
            Control::KalshiBookUpdate {
                sid: 1,
                action: BookAction::Add,
                ..
            }
        ));
        seq += 1;
        feed_source(
            &mut worker,
            &fence,
            super::Provider::Kalshi,
            book_frame(
                seq,
                &next.market_id,
                r#"[["0.36","1"]]"#,
                r#"[["0.64","1"]]"#,
            )
            .as_bytes(),
            at,
            None,
        )
        .unwrap();
        let snapshot = worker.state.snapshot(at).unwrap();
        assert_eq!(snapshot.markets.len(), 2);
        assert_eq!(snapshot.bindings.len(), 4);
        assert_eq!(worker.tokens(), before);
        assert!(fence.current(fence.token()));
        let mut duplicates = 0;
        worker
            .advance(at, |e| {
                duplicates += e
                    .batch
                    .transactions
                    .iter()
                    .flat_map(|t| &t.changes)
                    .filter(|c| matches!(c, EvidenceChange::MarketBoundary { .. }))
                    .count();
                Ok(())
            })
            .unwrap();
        assert_eq!(duplicates, 0);
    }
}

#[tokio::test]
async fn same_socket_recovery_discards_in_progress_old_receive_then_restores_both_books() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let transport = Arc::new(transport::Transport::new(Environment::Demo).unwrap());
    let (step, mut steps) = mpsc::channel(1);
    let peer = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
        assert!(socket.next().await.unwrap().unwrap().is_text());
        for frame in [
            r#"{"type":"subscribed","msg":{"sid":1,"channel":"orderbook_delta"}}"#.to_owned(),
            book_frame(1, "KXBTC15M-0", r#"[["0.36","1"]]"#, r#"[["0.64","1"]]"#),
            book_frame(2, "KXBTC15M-1", r#"[["0.36","1"]]"#, r#"[["0.64","1"]]"#),
            book_frame(4, "KXBTC15M-0", "[]", "[]"),
        ] {
            socket.send(Message::Text(frame.into())).await.unwrap();
            steps.recv().await.unwrap();
        }
        let recovery = socket.next().await.unwrap().unwrap().into_text().unwrap();
        assert!(recovery.contains("get_snapshot"));
        // This first response is returned by the receive already pending before recovery began.
        socket
            .send(Message::Text(
                book_frame(5, "KXBTC15M-0", r#"[["0.36","1"]]"#, r#"[["0.64","1"]]"#).into(),
            ))
            .await
            .unwrap();
        steps.recv().await.unwrap();
        let repeated = socket.next().await.unwrap().unwrap().into_text().unwrap();
        assert!(repeated.contains("get_snapshot"));
        for (seq, id) in [(6, 0), (7, 1)] {
            socket
                .send(Message::Text(
                    book_frame(
                        seq,
                        &format!("KXBTC15M-{id}"),
                        r#"[["0.36","1"]]"#,
                        r#"[["0.64","1"]]"#,
                    )
                    .into(),
                ))
                .await
                .unwrap();
            steps.recv().await.unwrap();
        }
        let _ = socket.next().await;
    });
    let mut worker = SourceWorker::prepare(
        &all_source_strategy(),
        &source_markets(),
        transport.memory().clone(),
    )
    .unwrap();
    worker
        .connection(
            Provider::Kalshi,
            worker.tokens()[0],
            metten_engine::sources::Connection::Open,
            0,
        )
        .unwrap();
    let tokens = worker.tokens();
    let fence = Fence::new();
    let connection = transport::local_connection(address, Provider::Kalshi, fence.clone()).await;
    let (controls, mut controls_rx) = mpsc::channel(7);
    worker.controls[0] = Some(controls.clone());
    controls
        .send(Control::KalshiSubscribe {
            id: 1,
            channel: Channel::Book,
            markets: source_markets().into_iter().map(|m| m.market_id).collect(),
        })
        .await
        .unwrap();
    let (intake, mut receipts) = intake();
    let (stop, stopped) = watch::channel(false);
    let progress = watch::channel(transport::Progress::new()).0;
    let service_transport = transport.clone();
    let service = tokio::spawn(async move {
        service_transport
            .serve(
                connection,
                &mut controls_rx,
                intake,
                tokens,
                stopped,
                Some(progress),
            )
            .await
    });
    for i in 0..7 {
        let mut receipt = tokio::time::timeout(SHUTDOWN, receipts.recv())
            .await
            .unwrap()
            .unwrap();
        receipt.receipt_ms = Some(0);
        let result = worker.process(receipt, 0, 0, |_| Ok(()));
        if i == 4 {
            assert_eq!(result, Err(Failure::Stopped))
        } else {
            result.unwrap();
        }
        step.send(()).await.unwrap();
    }
    assert!(fence.current(fence.token()));
    let initialized = worker
        .state
        .snapshot(0)
        .unwrap()
        .bindings
        .into_iter()
        .filter(|b| b.requirement.field == "buyable_ask" && b.initialized)
        .count();
    assert_eq!(initialized, 4);
    assert_eq!(transport.attempts(Provider::Kalshi).unwrap(), [0, 0, 3]);
    stop.send_replace(true);
    assert_eq!(
        tokio::time::timeout(SHUTDOWN, service)
            .await
            .unwrap()
            .unwrap(),
        Err(Failure::Stopped)
    );
    peer.await.unwrap();
}

#[tokio::test]
async fn source_context_charge_lives_until_its_retained_control_handle_is_dropped() {
    let memory = memory::Memory::default();
    let worker = SourceWorker::prepare(&all_source_strategy(), &[], memory.clone()).unwrap();
    let mut owner = Coordinator::new();
    let mut handle = owner.start_sources(worker).unwrap();
    while handle.latest.borrow().is_none() {
        handle.latest.changed().await.unwrap();
    }
    owner.shutdown(Instant::now() + SHUTDOWN).await.unwrap();
    assert!(owner.finished());
    assert!(memory.used() >= 64 * 1024);
    drop(handle);
    assert_eq!(memory.used(), 0);
}

#[test]
fn metadata_revocation_discards_book_baseline_before_new_generation_deltas() {
    use metten_engine::sources::{Connection, Stream};
    let mut worker = SourceWorker::prepare(
        &all_source_strategy(),
        &source_markets(),
        memory::Memory::default(),
    )
    .unwrap();
    let fence = Fence::new();
    worker
        .connection(Provider::Kalshi, worker.tokens()[0], Connection::Open, 0)
        .unwrap();
    for (sid, channel) in [(1, "orderbook_delta"), (4, "market_lifecycle_v2")] {
        feed_source(
            &mut worker,
            &fence,
            Provider::Kalshi,
            format!(r#"{{"type":"subscribed","msg":{{"sid":{sid},"channel":"{channel}"}}}}"#)
                .as_bytes(),
            0,
            None,
        )
        .unwrap();
    }
    feed_source(
        &mut worker,
        &fence,
        Provider::Kalshi,
        book_frame(1, "KXBTC15M-0", r#"[["0.36","1"]]"#, r#"[["0.64","1"]]"#).as_bytes(),
        0,
        None,
    )
    .unwrap();
    let before = worker.snapshot(0).unwrap();
    feed_source(
        &mut worker,
        &fence,
        Provider::Kalshi,
        br#"{"type":"market_lifecycle_v2","sid":4,"seq":1,"msg":{"market_ticker":"KXBTC15M-0"}}"#,
        0,
        None,
    )
    .unwrap();
    assert!(!before.stream_current(Stream::Book));
    assert!(!before.stream_current(Stream::Metadata));
    assert!(before.stream_current(Stream::Brti));
    feed_source(&mut worker,&fence,Provider::Kalshi,br#"{"type":"orderbook_delta","sid":1,"seq":2,"msg":{"market_ticker":"KXBTC15M-0","side":"yes","price_dollars":"0.36","delta_fp":"1"}}"#,0,None).unwrap();
    assert!(
        worker
            .state
            .snapshot(0)
            .unwrap()
            .bindings
            .iter()
            .filter(|b| b.requirement.field == "buyable_ask")
            .all(|b| !b.initialized)
    );
    feed_source(
        &mut worker,
        &fence,
        Provider::Kalshi,
        book_frame(3, "KXBTC15M-0", r#"[["0.40","1"]]"#, r#"[["0.60","1"]]"#).as_bytes(),
        0,
        None,
    )
    .unwrap();
    assert_eq!(
        worker
            .state
            .snapshot(0)
            .unwrap()
            .bindings
            .iter()
            .filter(|b| b.requirement.field == "buyable_ask" && b.initialized)
            .count(),
        2
    );
}

#[test]
fn current_next_details_are_scoped_and_retired_metadata_cannot_reopen_a_slot() {
    use metten_engine::sources::{Connection, Stream};
    let mut worker = SourceWorker::prepare(
        &all_source_strategy(),
        &source_markets(),
        memory::Memory::default(),
    )
    .unwrap();
    let fence = Fence::new();
    worker
        .connection(Provider::Kalshi, worker.tokens()[0], Connection::Open, 0)
        .unwrap();
    feed_source(
        &mut worker,
        &fence,
        Provider::Kalshi,
        br#"{"type":"subscribed","msg":{"sid":1,"channel":"orderbook_delta"}}"#,
        0,
        None,
    )
    .unwrap();
    for (seq, id, qty) in [(1, 0, "2"), (2, 1, "7")] {
        let no = format!(r#"[["0.64","{qty}"]]"#);
        feed_source(
            &mut worker,
            &fence,
            Provider::Kalshi,
            book_frame(seq, &format!("KXBTC15M-{id}"), r#"[["0.36","1"]]"#, &no).as_bytes(),
            0,
            None,
        )
        .unwrap();
    }
    let before = worker.snapshot(0).unwrap();
    for (id, want) in [(0, 2_000_000), (1, 7_000_000)] {
        let Some(wire::Details::Book { quantities, .. }) = before
            .details(Stream::Book, Some(&format!("KXBTC15M-{id}")))
            .unwrap()
        else {
            panic!("book details")
        };
        assert_eq!(quantities[2].unwrap().millionths(), want);
    }
    assert!(matches!(
        before.details(Stream::Book, None),
        Err(Failure::InvalidRequest)
    ));
    worker.advance(900000, |_| Ok(())).unwrap();
    assert!(!before.stream_current(Stream::Book));
    assert_eq!(
        worker.install_markets(
            &source_markets(),
            worker.tokens()[Stream::Metadata as usize],
            900000,
            |_| Ok(())
        ),
        Err(Failure::Stopped)
    );
    let now = worker.snapshot(900000).unwrap();
    assert!(
        now.details(Stream::Book, Some("KXBTC15M-0"))
            .unwrap()
            .is_none()
    );
    assert!(
        now.details(Stream::Book, Some("KXBTC15M-1"))
            .unwrap()
            .is_some()
    );
    assert_eq!(now.snapshot().unwrap().markets.len(), 1);
}

#[test]
fn native_stop_revokes_a_pending_controlled_consumer_before_more_ordinary_work() {
    use metten_engine::strategy::*;
    let strategy =
        ValidatedStrategy::parse(include_str!("../../../../examples/learning.json")).unwrap();
    let markets = source_markets();
    let memory = memory::Memory::default();
    let mut worker = SourceWorker::prepare(&strategy, &markets, memory.clone()).unwrap();
    let bindings: Vec<_> = worker
        .state
        .snapshot(0)
        .unwrap()
        .bindings
        .into_iter()
        .map(|b| (*b.binding).clone())
        .collect();
    let ids: Vec<_> = bindings.iter().map(|b| b.binding_id).collect();
    let mut evaluator = Evaluator::new(
        strategy,
        RunContext {
            strategy_version: "controlled".into(),
            run_id: "pending-stop".into(),
            go_time: "controlled".into(),
            series_id: "KXBTC15M".into(),
            markets,
            bindings,
        },
    )
    .unwrap();
    worker
        .connection(
            Provider::Kalshi,
            worker.tokens()[0],
            metten_engine::sources::Connection::Open,
            0,
        )
        .unwrap();
    let fence = Fence::new();
    feed_source(
        &mut worker,
        &fence,
        Provider::Kalshi,
        br#"{"type":"subscribed","msg":{"sid":1,"channel":"orderbook_delta"}}"#,
        0,
        None,
    )
    .unwrap();
    let bytes = book_frame(1, "KXBTC15M-0", r#"[["0.36","1"]]"#, r#"[["0.64","1"]]"#);
    let mut item = Intake::new(
        Provider::Kalshi,
        &fence,
        memory.copy(bytes.as_bytes()).unwrap(),
        Instant::now(),
    );
    item.receipt_ms = Some(0);
    item.source_tokens = Some(worker.tokens());
    worker
        .process(item, 0, 0, |effect| {
            evaluator.begin(effect.batch).unwrap();
            Ok(())
        })
        .unwrap();
    let stamp = worker.state.stamp(&ids).unwrap();
    let view = worker.snapshot(0).unwrap();
    let tokens = worker.tokens();
    fence.revoke();
    assert!(!view.stream_current(metten_engine::sources::Stream::Book));
    let mut late = Intake::new(
        Provider::Kalshi,
        &fence,
        memory.copy(bytes.as_bytes()).unwrap(),
        Instant::now(),
    );
    late.source_tokens = Some(tokens);
    late.receipt_ms = Some(0);
    assert_eq!(
        worker.process(late, 0, 0, |_| panic!(
            "no second batch during pending Stop"
        )),
        Err(Failure::Stopped)
    );
    worker.observe_stops(0).unwrap();
    assert!(!worker.state.is_current(&stamp));
    assert!(matches!(
        evaluator.process_slice(SliceControl::Stop, None),
        SliceResult::Stopped
    ));
    assert!(matches!(
        evaluator.process_slice(SliceControl::Continue, None),
        SliceResult::Stopped
    ));
}

#[tokio::test]
async fn ping_burst_replies_do_not_wait_for_a_subscription_permit() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::Message;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let transport = Arc::new(transport::Transport::controlled(
        listener.local_addr().unwrap(),
    ));
    let (observed, receive) = tokio::sync::oneshot::channel();
    let peer = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
        assert!(socket.next().await.unwrap().unwrap().is_text());
        socket.send(Message::Ping(vec![1].into())).await.unwrap();
        socket.send(Message::Ping(vec![2].into())).await.unwrap();
        tokio::time::timeout(Duration::from_millis(250), async {
            loop {
                match socket.next().await.unwrap().unwrap() {
                    Message::Pong(bytes) if bytes.as_ref() == [2] => break,
                    Message::Pong(_) => (),
                    other => panic!("pong must precede the next rate-limited control: {other:?}"),
                }
            }
        })
        .await
        .unwrap();
        observed.send(()).unwrap();
        let _ = socket.next().await;
    });
    let fence = Fence::new();
    let (_initial, mut initial) = watch::channel(false);
    let connection = transport
        .connect(
            Provider::Coinbase,
            None,
            &mut initial,
            Instant::now() + SHUTDOWN,
            &fence,
        )
        .await
        .unwrap();
    let worker =
        SourceWorker::prepare(&all_source_strategy(), &[], transport.memory().clone()).unwrap();
    let tokens = worker.tokens();
    let (controls, mut controls_rx) = mpsc::channel(2);
    controls
        .send(Control::Coinbase { subscribe: true })
        .await
        .unwrap();
    controls
        .send(Control::Coinbase { subscribe: false })
        .await
        .unwrap();
    let (intake, _) = intake();
    let (stop, stopped) = watch::channel(false);
    let service_transport = transport.clone();
    let service = tokio::spawn(async move {
        service_transport
            .serve(connection, &mut controls_rx, intake, tokens, stopped, None)
            .await
    });
    tokio::time::timeout(SHUTDOWN, receive)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(transport.attempts(Provider::Coinbase).unwrap(), [0, 1, 1]);
    stop.send_replace(true);
    assert_eq!(
        tokio::time::timeout(SHUTDOWN, service)
            .await
            .unwrap()
            .unwrap(),
        Err(Failure::Stopped)
    );
    peer.await.unwrap();
}

#[tokio::test]
async fn delayed_handshake_subscribes_only_markets_still_retained_after_upgrade() {
    use futures_util::StreamExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let transport = Arc::new(transport::Transport::controlled(
        listener.local_addr().unwrap(),
    ));
    let (accepted, accept) = tokio::sync::oneshot::channel();
    let (release, released) = tokio::sync::oneshot::channel();
    let (observed, received) = tokio::sync::oneshot::channel();
    let peer = tokio::spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        accepted.send(()).unwrap();
        released.await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
        let command = socket.next().await.unwrap().unwrap();
        let command: serde_json::Value = serde_json::from_str(command.to_text().unwrap()).unwrap();
        assert_eq!(
            command["params"]["channels"],
            serde_json::json!(["orderbook_delta"])
        );
        assert_eq!(
            command["params"]["market_tickers"],
            serde_json::json!(["KXBTC15M-1"])
        );
        observed.send(()).unwrap();
        while socket.next().await.is_some_and(|m| m.is_ok()) {}
    });
    let mut markets = source_markets();
    for market in &mut markets {
        market.open_ms -= 899_000;
        market.close_ms -= 899_000;
    }
    let worker =
        SourceWorker::prepare(&all_source_strategy(), &markets, transport.memory().clone())
            .unwrap();
    let mut owner = Coordinator::new();
    let mut handle = owner.start_sources(worker).unwrap();
    owner
        .start_provider(
            Provider::Kalshi,
            transport.clone(),
            &mut handle,
            Some(("synthetic".into(), signing::Key::parse(&ed_pem()).unwrap())),
        )
        .unwrap();
    tokio::time::timeout(SHUTDOWN, accept)
        .await
        .unwrap()
        .unwrap();
    assert!(
        handle
            .latest
            .borrow()
            .as_ref()
            .unwrap()
            .snapshot()
            .unwrap()
            .markets
            .iter()
            .any(|m| m.descriptor.market_id == "KXBTC15M-0")
    );
    tokio::time::timeout(SHUTDOWN, async {
        loop {
            if handle.latest.borrow().as_ref().is_some_and(|v| {
                v.snapshot().is_ok_and(|v| {
                    v.markets
                        .iter()
                        .all(|m| m.descriptor.market_id != "KXBTC15M-0")
                })
            }) {
                break;
            }
            handle.latest.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    release.send(()).unwrap();
    tokio::time::timeout(SHUTDOWN, received)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(transport.attempts(Provider::Kalshi).unwrap()[1], 1);
    owner.shutdown(Instant::now() + SHUTDOWN).await.unwrap();
    peer.await.unwrap();
}

#[test]
fn fixed_display_reads_are_local_and_revoked_optional_sources_stay_scoped() {
    let transport = transport::Transport::new(Environment::Demo).unwrap();
    let mut worker =
        SourceWorker::prepare_display(transport.memory().clone(), Default::default()).unwrap();
    assert!(worker.membership([true, true, true, true], 0).is_ok());
    let view = worker.snapshot(0).unwrap();
    for _ in 0..20 {
        let value = view.wire_snapshot(10);
        assert!(value["owner"].is_string() && value["revision"].is_string());
        assert!(
            value["bindings"]
                .as_array()
                .unwrap()
                .iter()
                .all(|b| b["usable"] == false && b["history_ready"] == false)
        );
        for i in 0..4 {
            view.wire_details(i, 10).unwrap();
        }
    }
    for provider in [Provider::Kalshi, Provider::Coinbase, Provider::Kraken] {
        assert_eq!(transport.attempts(provider).unwrap(), [0, 0, 0]);
    }
    worker.membership([false, true, true, true], 1).unwrap();
    assert!(!view.stream_current(metten_engine::sources::Stream::Book));
    assert!(view.stream_current(metten_engine::sources::Stream::Brti));
}
#[tokio::test]
async fn isolated_transport_refuses_production_routes_before_spending() {
    let transport = transport::Transport::isolated().unwrap();
    let fence = Fence::new();
    let (_send, mut stop) = watch::channel(false);
    assert!(matches!(
        transport
            .get(
                &Route::ExchangeStatus,
                &mut stop,
                Instant::now() + SHUTDOWN,
                &fence
            )
            .await,
        Err(Failure::InvalidRequest)
    ));
    assert!(matches!(
        transport
            .connect(
                Provider::Coinbase,
                None,
                &mut stop,
                Instant::now() + SHUTDOWN,
                &fence
            )
            .await,
        Err(Failure::InvalidRequest)
    ));
    assert_eq!(transport.attempts(Provider::Kalshi).unwrap(), [0, 0, 0]);
    assert_eq!(transport.attempts(Provider::Coinbase).unwrap(), [0, 0, 0]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn fixture_dispatch_completes_only_after_real_decode_and_publication() {
    let transport = Arc::new(transport::Transport::isolated().unwrap());
    let mut owner = Coordinator::new();
    let mut handle = owner
        .start_sources(
            SourceWorker::prepare_display(transport.memory().clone(), Default::default()).unwrap(),
        )
        .unwrap();
    let disconnected = handle.clone();
    assert!(
        tokio::task::spawn_blocking(
            move || disconnected.dispatch_fixture(Provider::Coinbase, b"{}")
        )
        .await
        .unwrap()
        .is_err()
    );
    handle.enable(2, true).unwrap();
    owner
        .start_provider(Provider::Coinbase, transport.clone(), &mut handle, None)
        .unwrap();
    tokio::time::timeout(SHUTDOWN, async {
        loop {
            if handle.latest.borrow().as_ref().is_some_and(|v| {
                v.wire_snapshot(handle.elapsed_ms())["sources"][2]["connection"] == "open"
            }) {
                break;
            }
            handle.latest.changed().await.unwrap();
        }
    })
    .await
    .unwrap();
    let receipt = handle.clone();
    tokio::task::spawn_blocking(move||receipt.dispatch_fixture(Provider::Coinbase,br#"{"type":"last_match","product_id":"BTC-USD","trade_id":10,"price":"68000.12","time":"2026-11-16T00:00:00Z"}"#)).await.unwrap().unwrap();
    let view = handle.latest.borrow().clone().unwrap();
    let before = view.wire_snapshot(handle.elapsed_ms());
    assert_eq!(before["bindings"][1]["value"], "68000.12");
    let invalid = handle.clone();
    tokio::task::spawn_blocking(move || invalid.dispatch_fixture(Provider::Coinbase, b"not json"))
        .await
        .unwrap()
        .unwrap();
    let after = handle
        .latest
        .borrow()
        .clone()
        .unwrap()
        .wire_snapshot(handle.elapsed_ms());
    assert_eq!(after["bindings"][1]["usable"], false);
    assert_ne!(after["revision"], before["revision"]);
    assert!(!view.stream_current(metten_engine::sources::Stream::Coinbase));
    owner.shutdown(Instant::now() + SHUTDOWN).await.unwrap();
    assert!(owner.finished());
}

#[test]
fn source_failure_reason_survives_disconnect_publication_without_reviving_old_views() {
    use metten_engine::sources::{Connection, Stream};
    for good_first in [false, true] {
        let memory = memory::Memory::default();
        let mut worker = SourceWorker::prepare_display(memory, Default::default()).unwrap();
        worker.membership([false, false, true, true], 0).unwrap();
        let fence = Fence::new();
        worker
            .connection(
                Provider::Coinbase,
                worker.state.token(Stream::Coinbase),
                Connection::Open,
                0,
            )
            .unwrap();
        if good_first {
            feed_source(&mut worker, &fence, Provider::Coinbase, br#"{"type":"last_match","product_id":"BTC-USD","trade_id":10,"price":"68000.12","time":"2026-11-16T00:00:00Z"}"#, 0, None).unwrap();
        }
        let before = worker.snapshot(0).unwrap();
        assert_eq!(
            feed_source(
                &mut worker,
                &fence,
                Provider::Coinbase,
                b"not json",
                1,
                None
            ),
            Err(Failure::Protocol)
        );
        let published = worker.snapshot(1).unwrap().wire_snapshot(1);
        assert_eq!(published["bindings"][1]["reason"], "invalid_value");
        assert_eq!(published["bindings"][1]["usable"], false);
        assert_eq!(
            before.wire_snapshot(1)["bindings"][1]["reason"],
            "disconnected"
        );
        worker.observe_stops(2).unwrap();
        let after = worker.snapshot(2).unwrap();
        let later = after.wire_snapshot(2);
        assert_eq!(later["bindings"][1]["reason"], "invalid_value");
        assert_eq!(later["bindings"][1]["value"].is_null(), !good_first);
        assert_eq!(later["bindings"][1]["usable"], false);
        assert!(after.stream_current(Stream::Kraken));
        worker.membership([false, false, false, true], 3).unwrap();
        assert_eq!(
            after.wire_snapshot(3)["bindings"][1]["reason"],
            "disconnected"
        );
        assert_eq!(
            worker.snapshot(3).unwrap().wire_snapshot(3)["bindings"][1]["reason"],
            "disconnected"
        );
        worker.membership([false, false, true, true], 4).unwrap();
        worker
            .connection(
                Provider::Coinbase,
                worker.state.token(Stream::Coinbase),
                Connection::Open,
                4,
            )
            .unwrap();
        assert_ne!(
            worker.snapshot(4).unwrap().wire_snapshot(4)["bindings"][1]["reason"],
            "invalid_value"
        );
        let fresh = Fence::new();
        feed_source(&mut worker, &fresh, Provider::Coinbase, br#"{"type":"last_match","product_id":"BTC-USD","trade_id":11,"price":"68000.12","time":"2026-11-16T00:00:01Z"}"#, 4, None).unwrap();
        let current = worker.snapshot(4).unwrap();
        fresh.revoke();
        assert_eq!(
            current.wire_snapshot(4)["bindings"][1]["reason"],
            "disconnected"
        );
    }
}

#[test]
fn logical_kalshi_retirement_preserves_brti_and_releases_old_subscription_ids() {
    use metten_engine::sources::{Connection, Stream};
    let memory = memory::Memory::default();
    let mut worker =
        SourceWorker::prepare(&all_source_strategy(), &source_markets(), memory.clone()).unwrap();
    let (outbound, mut controls) = mpsc::channel(7);
    worker.controls[0] = Some(outbound);
    let fence = Fence::new();
    let progress = watch::channel(transport::Progress::new()).0;
    let feed = |worker: &mut SourceWorker, bytes: &[u8], at: u64| {
        let mut item = Intake::new(
            Provider::Kalshi,
            &fence,
            memory.copy(bytes).unwrap(),
            Instant::now(),
        );
        item.source_tokens = Some(worker.tokens());
        item.receipt_ms = Some(at);
        item.progress = Some(progress.clone());
        worker.process(item, at, 0, |_| Ok(()))
    };
    worker
        .connection(Provider::Kalshi, worker.tokens()[0], Connection::Open, 0)
        .unwrap();
    feed(
        &mut worker,
        br#"{"type":"subscribed","msg":{"sid":1,"channel":"orderbook_delta"}}"#,
        1,
    )
    .unwrap();
    feed(
        &mut worker,
        br#"{"type":"subscribed","msg":{"sid":3,"channel":"cfbenchmarks_value"}}"#,
        2,
    )
    .unwrap();
    while controls.try_recv().is_ok() {}
    let old = worker.snapshot(2).unwrap();
    worker.membership([false, true, true, true], 3).unwrap();
    assert!(!old.stream_current(Stream::Book));
    assert!(old.stream_current(Stream::Brti));
    assert!(
        matches!(controls.try_recv().unwrap(), Control::KalshiUnsubscribe { subscriptions, .. } if subscriptions == [1])
    );
    assert!(controls.try_recv().is_err());
    assert_eq!(
        feed(
            &mut worker,
            book_frame(2, "KXBTC15M-0", "[]", "[]").as_bytes(),
            4
        ),
        Err(Failure::Stopped)
    );
    assert!(
        progress.borrow().recovery.iter().all(Option::is_none),
        "retired prices cannot request snapshots"
    );
    assert!(controls.try_recv().is_err());
    worker.membership([true, true, true, true], 5).unwrap();
    while let Ok(control) = controls.try_recv() {
        assert!(
            !matches!(
                control,
                Control::KalshiSubscribe {
                    channel: Channel::Book,
                    ..
                }
            ),
            "book subscribe waits for old unsubscribe completion"
        );
    }
    assert_eq!(
        feed(
            &mut worker,
            book_frame(3, "KXBTC15M-0", "[]", "[]").as_bytes(),
            6
        ),
        Err(Failure::Stopped)
    );
    assert!(progress.borrow().recovery.iter().all(Option::is_none));
    feed(
        &mut worker,
        br#"{"type":"unsubscribed","sid":1,"seq":4}"#,
        7,
    )
    .unwrap();
    assert!(matches!(
        controls.try_recv().unwrap(),
        Control::KalshiSubscribe {
            channel: Channel::Book,
            ..
        }
    ));
    assert!(controls.try_recv().is_err());
    feed(
        &mut worker,
        br#"{"type":"subscribed","msg":{"sid":9,"channel":"orderbook_delta"}}"#,
        8,
    )
    .unwrap();
    feed(
        &mut worker,
        book_frame(1, "KXBTC15M-0", r#"[["0.36","1"]]"#, r#"[["0.64","1"]]"#)
            .replace("\"sid\":1", "\"sid\":9")
            .as_bytes(),
        9,
    )
    .unwrap();
    assert!(fence.current(fence.token()));
    assert!(worker.snapshot(9).unwrap().stream_current(Stream::Brti));
    assert!(
        worker
            .state
            .snapshot(9)
            .unwrap()
            .bindings
            .iter()
            .any(|b| b.requirement.field == "buyable_ask" && b.initialized)
    );
    worker.membership([false, true, true, true], 10).unwrap();
    worker.membership([true, true, true, true], 11).unwrap();
    worker.membership([false, true, true, true], 12).unwrap();
    while let Ok(control) = controls.try_recv() {
        assert!(!matches!(
            control,
            Control::KalshiSubscribe {
                channel: Channel::Book,
                ..
            }
        ));
    }
    feed(
        &mut worker,
        br#"{"type":"unsubscribed","sid":9,"seq":2}"#,
        13,
    )
    .unwrap();
    assert!(
        controls.try_recv().is_err(),
        "a cancelled reconnect stays disconnected"
    );
    assert!(worker.snapshot(13).unwrap().stream_current(Stream::Brti));
}

#[test]
fn provider_ended_brti_subscription_drops_the_connection_without_command_identity() {
    use metten_engine::sources::Connection;
    for ending in [
        r#"{"type":"error","sid":3,"seq":1,"msg":{"code":10,"msg":"stream ended"}}"#,
        r#"{"type":"error","sid":3,"seq":1,"msg":{"code":25,"msg":"stream ended"}}"#,
        r#"{"type":"unsubscribed","sid":3,"seq":1}"#,
    ] {
        let memory = memory::Memory::default();
        let mut worker =
            SourceWorker::prepare(&all_source_strategy(), &source_markets(), memory.clone())
                .unwrap();
        let fence = Fence::new();
        worker
            .connection(Provider::Kalshi, worker.tokens()[0], Connection::Open, 0)
            .unwrap();
        for (sid, channel) in [(1, "orderbook_delta"), (3, "cfbenchmarks_value")] {
            feed_source(
                &mut worker,
                &fence,
                Provider::Kalshi,
                format!(r#"{{"type":"subscribed","msg":{{"sid":{sid},"channel":"{channel}"}}}}"#)
                    .as_bytes(),
                0,
                None,
            )
            .unwrap();
        }
        feed_source(
            &mut worker,
            &fence,
            Provider::Kalshi,
            book_frame(1, "KXBTC15M-0", r#"[["0.36","1"]]"#, r#"[["0.64","1"]]"#).as_bytes(),
            0,
            None,
        )
        .unwrap();
        // Each ending is transient: the whole connection is dropped for the reconnect.
        assert_eq!(
            feed_source(
                &mut worker,
                &fence,
                Provider::Kalshi,
                ending.as_bytes(),
                1,
                None
            ),
            Err(Failure::Transport)
        );
        assert!(!fence.current(fence.token()));
        worker.observe_stops(1).unwrap();
        let wire = worker.snapshot(1).unwrap().wire_snapshot(1);
        assert_eq!(wire["sources"][0]["connection"], "disconnected");
        let mut kalshi = wire["bindings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|b| b["source"] == "brti" || b["field"] == "buyable_ask");
        assert!(kalshi.all(|b| b["usable"] == false), "{wire}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn disconnect_cancels_pending_connect_and_cannot_be_coalesced_into_old_permission() {
    let transport = transport::Transport::isolated().unwrap();
    let mut owner = Coordinator::new();
    let handle = owner
        .start_sources(
            SourceWorker::prepare_display(transport.memory().clone(), Default::default()).unwrap(),
        )
        .unwrap();
    handle.enable(2, true).unwrap();
    let before = handle.latest.borrow().clone().unwrap();
    let generation = before.wire_snapshot(handle.elapsed_ms())["bindings"][1]["generation"].clone();
    let pending = handle.intent_revision(2);
    handle.disable(2).unwrap();
    assert!(matches!(
        handle.enable_if_current(2, pending),
        Err(Failure::Stopped)
    ));
    handle
        .enable_if_current(2, handle.intent_revision(2))
        .unwrap();
    let after = handle
        .latest
        .borrow()
        .clone()
        .unwrap()
        .wire_snapshot(handle.elapsed_ms());
    assert_ne!(after["bindings"][1]["generation"], generation);
    assert!(!before.stream_current(metten_engine::sources::Stream::Coinbase));
    owner.shutdown(Instant::now() + SHUTDOWN).await.unwrap();
}

#[test]
fn intake_arrival_interrupts_idle_wait_without_lost_wake() {
    for arrive_before_wait in [true, false] {
        let (tx, mut rx) = intake();
        let (registered_tx, registered_rx) = std::sync::mpsc::channel();
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let worker = std::thread::spawn(move || {
            let idle = Arc::new(IntakeWake::default());
            let waker = std::task::Waker::from(idle.clone());
            assert!(matches!(
                poll_intake(&mut rx, &waker),
                Err(mpsc::error::TryRecvError::Empty)
            ));
            registered_tx.send(()).unwrap();
            ready_rx.recv().unwrap();
            idle.wait(Duration::from_secs(2));
            assert!(poll_intake(&mut rx, &waker).is_ok());
            done_tx.send(()).unwrap();
        });
        registered_rx.recv().unwrap();
        if !arrive_before_wait {
            ready_tx.send(()).unwrap();
            std::thread::sleep(Duration::from_millis(20));
        }
        let fence = Fence::new();
        admit(
            &tx,
            &fence,
            Intake::new(
                Provider::Coinbase,
                &fence,
                memory::Memory::default().copy(b"{}").unwrap(),
                Instant::now(),
            ),
        )
        .unwrap();
        if arrive_before_wait {
            ready_tx.send(()).unwrap();
        }
        let result = done_rx.recv_timeout(Duration::from_millis(500));
        worker.join().unwrap();
        assert!(
            result.is_ok(),
            "arrival must interrupt idle wait, including before park"
        );
    }
}

#[test]
fn intake_notification_survives_a_consumed_park_token() {
    let (ready, registered) = std::sync::mpsc::channel();
    let (notified, notification) = std::sync::mpsc::channel();
    let (done, completion) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let idle = Arc::new(IntakeWake::default());
        ready.send(idle.clone()).unwrap();
        notification.recv().unwrap();
        std::thread::park_timeout(Duration::ZERO);
        idle.wait(Duration::from_secs(2));
        done.send(()).unwrap();
    });
    let idle = registered.recv().unwrap();
    std::task::Waker::from(idle).wake_by_ref();
    notified.send(()).unwrap();
    let result = completion.recv_timeout(Duration::from_millis(500));
    worker.join().unwrap();
    assert!(
        result.is_ok(),
        "arrival flag must survive another wait consuming the park token"
    );
}

#[test]
fn kalshi_provenance_survives_real_decode_and_details_projection() {
    use metten_engine::sources::Connection;
    let mut worker = SourceWorker::prepare(
        &all_source_strategy(),
        &source_markets(),
        memory::Memory::default(),
    )
    .unwrap();
    let fence = Fence::new();
    worker
        .connection(Provider::Kalshi, worker.tokens()[0], Connection::Open, 0)
        .unwrap();
    let frames: &[&[u8]] = &[
        br#"{"type":"subscribed","msg":{"sid":1,"channel":"orderbook_delta"}}"#,
        br#"{"type":"orderbook_snapshot","sending_ts_ms":1700000000001,"sid":1,"seq":1,"msg":{"market_ticker":"KXBTC15M-0","clock":7,"yes_dollars_fp":[["0.36","2"]],"no_dollars_fp":[["0.64","3"]]}}"#,
        br#"{"type":"orderbook_delta","sending_ts_ms":1700000000003,"sid":1,"seq":2,"msg":{"market_ticker":"KXBTC15M-0","clock":8,"ts_ms":1700000000002,"side":"yes","price_dollars":"0.36","delta_fp":"1"}}"#,
        br#"{"type":"subscribed","msg":{"sid":2,"channel":"trade"}}"#,
        br#"{"type":"trade","sending_ts_ms":1700000000005,"sid":2,"seq":9007199254740993,"msg":{"market_ticker":"KXBTC15M-0","trade_id":"trade-1","ts_ms":1700000000004,"yes_price_dollars":"0.36","no_price_dollars":"0.64"}}"#,
        br#"{"type":"subscribed","msg":{"sid":3,"channel":"cfbenchmarks_value"}}"#,
        br#"{"type":"cfbenchmarks_value_indexlist","sid":3,"seq":1,"msg":{"index_ids":["BRTI"]}}"#,
        br#"{"type":"cfbenchmarks_value","sending_ts_ms":1700000000008,"sid":3,"seq":2,"msg":{"index_id":"BRTI","received_at":1700000000007,"data":"{\"id\":\"BRTI\",\"time\":1700000000006,\"value\":\"68000.12\"}"}}"#,
    ];
    for frame in frames {
        feed_source(&mut worker, &fence, Provider::Kalshi, frame, 0, None).unwrap();
    }
    let view = worker.snapshot(0).unwrap();
    let details = view.wire_details(0, 0).unwrap();
    let values = details["values"].as_array().unwrap();
    let book = values
        .iter()
        .find(|v| v["detail"]["kind"] == "book")
        .unwrap();
    assert_eq!(book["provider_time_utc"], "1700000000002");
    assert_eq!(book["detail"]["sending_ts_ms"], "1700000000003");
    assert_eq!(book["detail"]["sid"], "1");
    assert_eq!(book["detail"]["sequence"], "2");
    let trade = values
        .iter()
        .find(|v| v["detail"]["kind"] == "trade")
        .unwrap();
    assert_eq!(trade["provider_time_utc"], "1700000000004");
    assert_eq!(trade["detail"]["sending_ts_ms"], "1700000000005");
    assert_eq!(trade["detail"]["sid"], "2");
    assert_eq!(trade["detail"]["sequence"], "9007199254740993");
    let brti = view.wire_details(1, 0).unwrap();
    let brti = &brti["values"][0];
    assert_eq!(brti["provider_time_utc"], "1700000000006");
    assert_eq!(brti["detail"]["received_at"], "1700000000007");
    assert_eq!(brti["detail"]["sending_ts_ms"], "1700000000008");
    assert_eq!(brti["detail"]["sid"], "3");
    assert_eq!(brti["detail"]["sequence"], "2");
    assert!(
        view.wire_snapshot(0)["bindings"]
            .as_array()
            .unwrap()
            .iter()
            .all(|b| b["usable"] == false)
    );
}

#[test]
fn retained_source_projection_reports_expiry_without_inventing_absence() {
    let (mut worker, fence) = prepared_rollover_worker();
    worker.lease = Some(2);
    feed_source(
        &mut worker,
        &fence,
        Provider::Kalshi,
        book_frame(3, "KXBTC15M-0", r#"[["0.36","1"]]"#, r#"[["0.64","1"]]"#).as_bytes(),
        1,
        None,
    )
    .unwrap();
    let view = worker.snapshot(1).unwrap();
    for (at, usable, reason) in [(1, true, None), (2, false, Some("stale_data"))] {
        let projected = view.wire_snapshot(at);
        for binding in projected["bindings"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|b| b["market_id"] == "KXBTC15M-0")
        {
            assert_eq!(binding["usable"], usable);
            assert_eq!(binding["reason"], serde_json::json!(reason));
            assert!(!binding["value"].is_null());
        }
    }
    assert_eq!(
        worker.snapshot(2).unwrap().wire_snapshot(2)["bindings"][0]["reason"],
        "stale_data"
    );
    let (mut worker, _fence) = prepared_rollover_worker();
    let projected = worker.snapshot(0).unwrap().wire_snapshot(900000);
    for binding in projected["bindings"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|b| b["market_id"] == "KXBTC15M-0")
    {
        assert_eq!(binding["usable"], false);
        assert_eq!(binding["reason"], "market_closed");
    }
    assert_eq!(projected["markets"][0]["preparation"], "expired");
    assert!(projected["current_market"].is_null());
    use metten_engine::sources::{Scope, Stream, Unavailable};
    worker
        .state
        .invalidate(Scope::Stream(Stream::Book), Unavailable::Gap, 1, None)
        .unwrap();
    assert_eq!(
        worker.snapshot(1).unwrap().wire_snapshot(900000)["bindings"][0]["reason"],
        "gap"
    );
}

#[test]
fn sources_header_names_only_a_verified_current_market() {
    use metten_engine::sources::{Scope, SourceEvent, Stream, Unavailable};
    let (mut worker, fence) = prepared_rollover_worker();
    let projected = worker.snapshot(1).unwrap().wire_snapshot(1);
    assert_eq!(projected["current_market"], "KXBTC15M-0");
    assert_eq!(projected["markets"][0]["verified"], true);
    worker
        .state
        .invalidate(
            Scope::Stream(Stream::Metadata),
            Unavailable::MetadataChanged,
            1,
            None,
        )
        .unwrap();
    let projected = worker.snapshot(1).unwrap().wire_snapshot(1);
    assert_eq!(projected["markets"][0]["verified"], false);
    assert!(projected["current_market"].is_null());
    worker
        .state
        .apply(source_envelope(
            2,
            SourceEvent::Metadata {
                token: worker.state.token(Stream::Metadata),
                market_id: "KXBTC15M-0".into(),
                verified: true,
            },
        ))
        .unwrap();
    let published = worker.snapshot(2).unwrap();
    let projected = published.wire_snapshot(2);
    assert_eq!(projected["markets"][0]["verified"], true);
    assert_eq!(projected["current_market"], "KXBTC15M-0");
    for frame in [
        br#"{"type":"subscribed","msg":{"sid":4,"channel":"market_lifecycle_v2"}}"#.as_slice(),
        br#"{"type":"market_lifecycle_v2","sid":4,"seq":1,"msg":{"market_ticker":"KXBTC15M-0"}}"#,
    ] {
        feed_source(&mut worker, &fence, Provider::Kalshi, frame, 2, None).unwrap();
    }
    // The same published view, whose captured market is still verified, loses its metadata permission.
    assert!(!published.stream_current(Stream::Metadata));
    let projected = published.wire_snapshot(2);
    assert_eq!(projected["markets"][0]["verified"], false);
    assert!(projected["current_market"].is_null());
}

#[test]
fn production_and_isolated_sources_keep_distinct_native_environments() {
    let production = transport::Transport::new(Environment::Production).unwrap();
    let isolated = transport::Transport::isolated().unwrap();
    assert_eq!(production.environment().name(), "production");
    assert_eq!(
        production.environment().socket(),
        "wss://external-api-ws.kalshi.com/trade-api/ws/v2"
    );
    assert_eq!(isolated.environment().name(), "demo");
    assert_ne!(
        production.environment().account(),
        isolated.environment().account()
    );
    assert!(!production.is_isolated());
    assert!(isolated.is_isolated());
}

#[tokio::test]
async fn socket_intake_waits_within_age_limit_and_remains_cancelable() {
    use futures_util::SinkExt;
    for mode in ["drain", "stop", "expire"] {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let peer = tokio::spawn(async move {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
            for n in 0..=RAW_SLOTS {
                socket
                    .send(tokio_tungstenite::tungstenite::Message::Text(
                        n.to_string().into(),
                    ))
                    .await
                    .unwrap();
            }
            futures_util::StreamExt::next(&mut socket).await;
        });
        let fence = Fence::new();
        let connection =
            transport::local_connection(address, Provider::Coinbase, fence.clone()).await;
        let transport = Arc::new(transport::Transport::new(Environment::Demo).unwrap());
        let (_control, mut controls) = mpsc::channel(1);
        let (tx, mut rx) = intake();
        let (signal, stop) = watch::channel(false);
        let source = metten_engine::sources::SourceState::display(Default::default()).unwrap();
        let tokens = metten_engine::sources::STREAMS.map(|stream| source.token(stream));
        let running = transport.clone();
        let task = tokio::spawn(async move {
            running
                .serve(connection, &mut controls, tx, tokens, stop, None)
                .await
        });
        tokio::time::timeout(SHUTDOWN, async {
            while transport.counters(Provider::Coinbase).unwrap()[4] < (RAW_SLOTS + 1) as u64 {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
        assert!(
            !task.is_finished(),
            "full intake must wait within the existing age limit"
        );
        if mode == "drain" {
            for n in 0..=RAW_SLOTS {
                let item = tokio::time::timeout(SHUTDOWN, rx.recv())
                    .await
                    .unwrap()
                    .unwrap();
                assert_eq!(item.bytes.as_slice(), n.to_string().as_bytes());
            }
        }
        if mode != "expire" {
            signal.send_replace(true);
        }
        let result = tokio::time::timeout(SHUTDOWN, task).await.unwrap().unwrap();
        assert_eq!(
            result,
            Err(if mode == "expire" {
                Failure::Deadline
            } else {
                Failure::Stopped
            })
        );
        assert!(!fence.current(fence.token()));
        peer.await.unwrap();
    }
}

/// Runs once, inside the first progress update made on `thread`: it holds that thread there until
/// the exchange has received the next command. This fixes the order of a real two-thread race.
struct HoldUntilSent {
    thread: std::thread::ThreadId,
    sent: std::sync::Mutex<std::sync::mpsc::Receiver<String>>,
    held: std::sync::Mutex<Option<String>>,
}
impl std::task::Wake for HoldUntilSent {
    fn wake(self: Arc<Self>) {
        if std::thread::current().id() == self.thread {
            *self.held.lock().unwrap() = self.sent.lock().unwrap().recv_timeout(WAIT).ok();
        }
    }
}
const WAIT: Duration = Duration::from_secs(10);
/// A task that never awaits blocks an ordinary runtime drop, so a failure must not wait for it.
struct Detached(Option<tokio::runtime::Runtime>);
impl Drop for Detached {
    fn drop(&mut self) {
        self.0.take().unwrap().shutdown_background();
    }
}

/// Issue #145. The exchange receives "add the new market" before the worker, still installing that
/// market, decides whether to ask for new books. Every time limit runs on this test's own thread.
#[test]
fn a_new_market_added_before_its_book_request_keeps_the_connection_reading() {
    use futures_util::{SinkExt, StreamExt};
    use metten_engine::sources::Stream;
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;
    let runtime = Detached(Some(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(3)
            .enable_all()
            .build()
            .unwrap(),
    ));
    let runtime = runtime.0.as_ref().unwrap();
    let listener = runtime.block_on(TcpListener::bind("127.0.0.1:0")).unwrap();
    let address = listener.local_addr().unwrap();
    let (push, mut pushed) = mpsc::unbounded_channel::<String>();
    let (seen, commands) = std::sync::mpsc::channel::<String>();
    // Kalshi: answers each request that names books with one snapshot per market.
    runtime.spawn(async move {
        let (socket, _) = listener.accept().await.unwrap();
        let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
        let mut seq = 0;
        loop {
            tokio::select! {
                Some(frame) = pushed.recv() => socket.send(Message::Text(frame.into())).await.unwrap(),
                received = socket.next() => {
                    let Some(Ok(Message::Text(text))) = received else { return };
                    let command: serde_json::Value = serde_json::from_str(&text).unwrap();
                    let _ = seen.send(command["params"]["action"].as_str().unwrap().into());
                    for ticker in command["params"]["market_tickers"].as_array().unwrap() {
                        seq += 1;
                        let book = book_frame(seq, ticker.as_str().unwrap(), r#"[["0.36","1"]]"#, r#"[["0.64","1"]]"#);
                        socket.send(Message::Text(book.into())).await.unwrap();
                    }
                }
            }
        }
    });

    let transport = Arc::new(transport::Transport::controlled(address));
    let strategy = metten_engine::strategy::ValidatedStrategy::parse(include_str!(
        "../../../../examples/learning.json"
    ))
    .unwrap();
    let markets = source_markets();
    let mut worker =
        SourceWorker::prepare(&strategy, &markets[..1], transport.memory().clone()).unwrap();
    worker
        .connection(
            Provider::Kalshi,
            worker.tokens()[0],
            metten_engine::sources::Connection::Open,
            0,
        )
        .unwrap();
    let (outbound, mut controls) = mpsc::channel(7);
    worker.controls[0] = Some(outbound);
    let (intake, mut received) = intake();
    let progress = watch::channel(transport::Progress::new()).0;
    let (_stop, stopped) = watch::channel(false);
    let connection = runtime.block_on(transport::local_connection(
        address,
        Provider::Kalshi,
        Fence::new(),
    ));
    let (tokens, serving) = (worker.tokens(), progress.clone());
    let served = transport.clone();
    let task = runtime.spawn(async move {
        served
            .serve(
                connection,
                &mut controls,
                intake,
                tokens,
                stopped,
                Some(serving),
            )
            .await
    });

    // Feeds the worker what the connection reads until `done`, or gives up.
    let mut read_until = |worker: &mut SourceWorker, done: &dyn Fn(&SourceWorker) -> bool| {
        let end = std::time::Instant::now() + WAIT;
        while !done(worker) {
            if std::time::Instant::now() >= end {
                return false;
            }
            let Ok(mut item) = received.try_recv() else {
                std::thread::sleep(Duration::from_millis(1));
                continue;
            };
            item.receipt_ms = Some(0);
            let _ = worker.process(item, 0, 0, |_| Ok(()));
        }
        true
    };
    // Every listed market shows a book received since the last change.
    let fresh_books = |worker: &SourceWorker| {
        let view = worker.state.snapshot(0).unwrap();
        view.bindings.iter().all(|b| b.initialized)
    };
    let install = |worker: &mut SourceWorker, markets| {
        let token = worker.tokens()[Stream::Metadata as usize];
        worker
            .install_markets(markets, token, 0, |_| Ok(()))
            .unwrap();
    };
    // A closed exchange shows up below as a connection that stopped reading.
    let change = |seq: u32| {
        let _ = push.send(format!(
            r#"{{"type":"market_lifecycle_v2","sid":4,"seq":{seq},"msg":{{"market_ticker":"KXBTC15M-0"}}}}"#
        ));
    };
    for (sid, channel) in [(1, "orderbook_delta"), (4, "market_lifecycle_v2")] {
        push.send(format!(
            r#"{{"type":"subscribed","msg":{{"sid":{sid},"channel":"{channel}"}}}}"#
        ))
        .unwrap();
    }

    // An ordinary change first: the worker asks for the book again and gets it.
    let before = worker.tokens();
    change(1);
    assert!(read_until(&mut worker, &|w| w.tokens() != before));
    install(&mut worker, &markets[..1]);
    assert!(read_until(&mut worker, &|w| fresh_books(w)
        && progress.borrow().recovery.iter().all(Option::is_none)));

    // The next change brings a new market, whose "add" overtakes the worker.
    let before = worker.tokens();
    change(2);
    assert!(read_until(&mut worker, &|w| w.tokens() != before));
    while commands.try_recv().is_ok() {}
    let hold = Arc::new(HoldUntilSent {
        thread: std::thread::current().id(),
        sent: std::sync::Mutex::new(commands),
        held: std::sync::Mutex::new(None),
    });
    let mut updates = progress.subscribe();
    {
        let mut update = std::pin::pin!(updates.changed());
        let waker = std::task::Waker::from(hold.clone());
        assert!(
            update
                .as_mut()
                .poll(&mut std::task::Context::from_waker(&waker))
                .is_pending()
        );
        install(&mut worker, &markets);
    }
    assert_eq!(hold.held.lock().unwrap().as_deref(), Some("add_markets"));

    let fresh = read_until(&mut worker, &fresh_books);
    // A stuck connection reads nothing more, whatever the exchange sends.
    let last = received_messages(&transport);
    change(3);
    let end = std::time::Instant::now() + WAIT;
    while received_messages(&transport) == last {
        assert!(
            std::time::Instant::now() < end,
            "the connection stopped reading: task ended: {}, books fresh: {fresh}",
            task.is_finished()
        );
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(fresh, "the new markets never got a fresh book");
}
fn received_messages(transport: &transport::Transport) -> u64 {
    transport.counters(Provider::Kalshi).unwrap()[4]
}

/// A provider task and its source worker over a controlled peer, reading only BRTI: no market is
/// current, as while every strategy waits. The test passes each frame on to the worker itself.
struct Dropping {
    owner: Coordinator,
    handle: SourceHandle,
    transport: Arc<transport::Transport>,
    frames: mpsc::Receiver<Intake>,
    worker: mpsc::Sender<Intake>,
    drop_first: Option<tokio::sync::oneshot::Sender<()>>,
    peer: tokio::task::JoinHandle<()>,
}
impl Dropping {
    /// The first connection ends when `drop_first` is sent; later ones stay up.
    async fn start() -> Self {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let transport = Arc::new(transport::Transport::controlled(
            listener.local_addr().unwrap(),
        ));
        let (drop_first, dropped) = tokio::sync::oneshot::channel();
        let peer = tokio::spawn(async move {
            let mut dropped = Some(dropped);
            let mut held = Vec::new();
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
                // The BRTI subscribe, then the index list the worker asks for once it is accepted.
                for reply in [
                    r#"{"type":"subscribed","msg":{"sid":3,"channel":"cfbenchmarks_value"}}"#
                        .to_owned(),
                    brti_index_list(1, true),
                ] {
                    socket.next().await.unwrap().unwrap();
                    socket.send(Message::Text(reply.into())).await.unwrap();
                }
                match dropped.take() {
                    Some(dropped) => dropped.await.unwrap(),
                    None => held.push(socket),
                }
            }
        });
        let worker =
            SourceWorker::prepare_display(transport.memory().clone(), Default::default()).unwrap();
        let mut owner = Coordinator::new();
        let mut handle = owner.start_sources(worker).unwrap();
        handle.enable(1, true).unwrap();
        let (tap, frames) = intake();
        let worker = std::mem::replace(&mut handle.intake, tap);
        owner
            .start_provider(
                Provider::Kalshi,
                transport.clone(),
                &mut handle,
                Some(("synthetic".into(), signing::Key::parse(&ed_pem()).unwrap())),
            )
            .unwrap();
        Self {
            owner,
            handle,
            transport,
            frames,
            worker,
            drop_first: Some(drop_first),
            peer,
        }
    }
    async fn frame(&mut self) -> Intake {
        tokio::time::timeout(Duration::from_secs(20), self.frames.recv())
            .await
            .expect("no Kalshi connection: the provider task gave up without a word")
            .unwrap()
    }
    /// Drops the first connection while the worker is part-way through its last frame. The worker
    /// finishes that frame `stall` after the drop; with `first`, before the provider task has
    /// looked at why its session ended.
    async fn drop_mid_frame(&mut self, stall: Duration, first: bool) {
        let accepted = self.frame().await;
        self.worker.send(accepted).await.unwrap();
        let item = self.frame().await;
        let progress = item.progress.clone().unwrap();
        let retry = item.retry.clone().unwrap();
        let fence = item.fence.clone();
        let (worker, drop_first) = (self.worker.clone(), self.drop_first.take().unwrap());
        tokio::task::spawn_blocking(move || {
            // Let the provider task go back to waiting on its socket.
            std::thread::sleep(Duration::from_millis(100));
            // The worker takes `progress` after it finds the frame current and before it decodes.
            let decoding = progress.borrow();
            // The provider task takes `retry` after it revokes the session and before it reads
            // the session's cause.
            let ending = first.then(|| retry.lock().unwrap());
            assert!(worker.try_send(item).is_ok());
            std::thread::sleep(Duration::from_millis(100));
            drop_first.send(()).unwrap();
            let deadline = std::time::Instant::now() + SHUTDOWN;
            while fence.current(fence.token()) {
                assert!(
                    std::time::Instant::now() < deadline,
                    "the drop was not seen"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            std::thread::sleep(stall);
            drop(decoding);
            std::thread::sleep(Duration::from_millis(200));
            drop(ending);
        })
        .await
        .unwrap();
    }
    /// The second connection is up, its frames are taken, and the task still answers a stop.
    async fn reconnects_and_stops(mut self) {
        for _ in 0..2 {
            let item = self.frame().await;
            self.worker.send(item).await.unwrap();
        }
        tokio::time::timeout(SHUTDOWN, async {
            loop {
                let view = self.handle.latest.borrow_and_update().clone().unwrap();
                if view.wire_snapshot(0)["sources"][1]["connection"] == "open" {
                    break;
                }
                self.handle.latest.changed().await.unwrap();
            }
        })
        .await
        .expect("the new connection was not published as open");
        assert!(self.owner.active(Provider::Kalshi));
        assert_eq!(self.transport.attempts(Provider::Kalshi).unwrap()[1], 2);
        let asked = Instant::now();
        self.owner
            .shutdown(Instant::now() + SHUTDOWN)
            .await
            .unwrap();
        assert!(asked.elapsed() < Duration::from_secs(1));
        self.peer.abort();
    }
}

/// Issue #163: a connection dropped while the worker decoded its last frame. The worker's
/// "stopped" for that frame is not a stop request and must not end the provider task.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_drop_during_a_frame_reconnects() {
    let mut feed = Dropping::start().await;
    feed.drop_mid_frame(Duration::ZERO, true).await;
    feed.reconnects_and_stops().await;
}

/// Issue #163: no newer view for longer than `SHUTDOWN` after a drop must not end the task.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_drop_reconnects_after_the_worker_is_late_with_a_new_view() {
    let mut feed = Dropping::start().await;
    feed.drop_mid_frame(SHUTDOWN + Duration::from_secs(2), false)
        .await;
    feed.reconnects_and_stops().await;
}

/// A peer that answers every handshake with `status`, and one series' Kalshi task over it.
async fn refusing(
    status: &'static str,
    credential: Option<(String, signing::Key)>,
) -> (Coordinator, SourceHandle, Arc<transport::Transport>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let transport = Arc::new(transport::Transport::controlled(
        listener.local_addr().unwrap(),
    ));
    drop(tokio::spawn(async move {
        loop {
            let (mut socket, _) = listener.accept().await.unwrap();
            let _ = socket.read(&mut [0; 4096]).await;
            let reply =
                format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let _ = socket.write_all(reply.as_bytes()).await;
        }
    }));
    let worker =
        SourceWorker::prepare_display(transport.memory().clone(), Default::default()).unwrap();
    let mut owner = Coordinator::new();
    let mut handle = owner.start_sources(worker).unwrap();
    handle.enable(1, true).unwrap();
    owner
        .start_provider(Provider::Kalshi, transport.clone(), &mut handle, credential)
        .unwrap();
    (owner, handle, transport)
}

/// Refused access and missing or bad credentials end the task after one try and stay ended.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn refused_access_and_bad_credentials_end_the_task_without_a_retry() {
    let key = || signing::Key::parse(&ed_pem()).unwrap();
    for (credential, attempts, shown, why) in [
        (
            Some(("synthetic".to_owned(), key())),
            1,
            "access_refused",
            "Denied",
        ),
        (
            Some(("bad id\n".to_owned(), key())),
            0,
            "disconnected",
            "InvalidCredential",
        ),
        (None, 0, "missing_credentials", "Missing"),
    ] {
        let (mut owner, handle, transport) = refusing("401 Unauthorized", credential).await;
        // Longer than the first retry's wait.
        tokio::time::sleep(Duration::from_secs(7)).await;
        assert!(!owner.active(Provider::Kalshi), "{shown}");
        assert_eq!(
            handle.logged(),
            [format!("task ended: not retried: {why}")],
            "{shown}"
        );
        assert_eq!(
            transport.attempts(Provider::Kalshi).unwrap()[1],
            attempts,
            "{shown}"
        );
        let view = handle.latest.borrow().clone().unwrap();
        assert_eq!(view.wire_snapshot(0)["sources"][1]["connection"], shown);
        owner.shutdown(Instant::now() + SHUTDOWN).await.unwrap();
    }
}

/// A handshake that fails for another reason is tried again, spaced out: never a tight loop. A
/// stop ends that wait at once and leaves another series' connection alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unexpected_handshake_failure_is_retried_slowly_and_stops_promptly() {
    let credential = Some(("synthetic".into(), signing::Key::parse(&ed_pem()).unwrap()));
    let mut other = Dropping::start().await;
    for _ in 0..2 {
        let item = other.frame().await;
        other.worker.send(item).await.unwrap();
    }
    let (mut owner, _handle, transport) = refusing("400 Bad Request", credential).await;
    tokio::time::sleep(Duration::from_secs(12)).await;
    assert!(
        owner.active(Provider::Kalshi),
        "one odd reply ended the task"
    );
    // At 0 s and 5 s; the next is due at 15 s.
    assert_eq!(transport.attempts(Provider::Kalshi).unwrap()[1], 2);
    let asked = Instant::now();
    owner
        .stop_provider(Provider::Kalshi, Instant::now() + SHUTDOWN)
        .await
        .unwrap();
    assert!(asked.elapsed() < Duration::from_secs(1));
    owner.shutdown(Instant::now() + SHUTDOWN).await.unwrap();
    assert!(other.owner.active(Provider::Kalshi));
    other
        .owner
        .shutdown(Instant::now() + SHUTDOWN)
        .await
        .unwrap();
    other.peer.abort();
}

/// A process frozen well past the end of a retry wait (`SIGSTOP`, a starved host) has not been
/// asked to stop: the task tries again. This runtime has one thread, so blocking it is the freeze.
#[tokio::test]
async fn a_freeze_during_the_retry_wait_does_not_end_the_task() {
    let credential = Some(("synthetic".into(), signing::Key::parse(&ed_pem()).unwrap()));
    let (mut owner, handle, transport) = refusing("400 Bad Request", credential).await;
    let attempts = || transport.attempts(Provider::Kalshi).unwrap()[1];
    while attempts() == 0 {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    // The first wait is 5 s.
    std::thread::sleep(Duration::from_secs(14));
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(handle.logged(), Vec::<String>::new());
    assert!(owner.active(Provider::Kalshi));
    assert_eq!(attempts(), 2);
    owner.shutdown(Instant::now() + SHUTDOWN).await.unwrap();
    assert_eq!(handle.logged(), ["task ended: stop requested"]);
}

/// A provider task that ends because its series' source worker is gone says so. Every kind of
/// requested stop is logged as one.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dead_source_worker_is_not_logged_as_a_requested_stop() {
    #[derive(Debug, PartialEq)]
    enum End {
        WorkerDies,
        StopProvider,
        Shutdown,
        Revocation,
    }
    for end in [
        End::WorkerDies,
        End::StopProvider,
        End::Shutdown,
        End::Revocation,
    ] {
        let mut feed = Dropping::start().await;
        for _ in 0..2 {
            let item = feed.frame().await;
            feed.worker.send(item).await.unwrap();
        }
        let deadline = Instant::now() + SHUTDOWN;
        match end {
            // An epoch no clock can have ends the worker thread with an error.
            End::WorkerDies => drop(feed.handle.schedule.send_replace(Some(ScheduleLoss {
                epoch: Some(i64::MIN),
                reason: metten_engine::sources::Unavailable::MetadataChanged,
                terminal: false,
            }))),
            End::StopProvider => feed
                .owner
                .stop_provider(Provider::Kalshi, deadline)
                .await
                .unwrap(),
            End::Shutdown => feed.owner.shutdown(deadline).await.unwrap(),
            End::Revocation => feed.owner.revocation().revoke(),
        }
        while feed.owner.active(Provider::Kalshi) {
            assert!(Instant::now() < deadline, "{end:?}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let why = if end == End::WorkerDies {
            "task ended: its source worker ended without a stop request"
        } else {
            "task ended: stop requested"
        };
        assert_eq!(feed.handle.logged().last().unwrap(), why, "{end:?}");
        feed.owner
            .shutdown(Instant::now() + SHUTDOWN)
            .await
            .unwrap();
        feed.peer.abort();
    }
}

/// What the fake Kalshi does now; `Default` is a healthy one. Shared by every start a test makes,
/// as Docker's restarts meet the same Kalshi.
#[derive(Clone, Default)]
struct Trouble {
    /// No connection is accepted, and open ones are dropped.
    down: bool,
    /// The status of every connection attempt and of every market read, if not a success.
    handshake: Option<&'static str>,
    reads: Option<&'static str>,
    /// Channels whose subscribe is refused, with the code.
    refused: Vec<(&'static str, u32)>,
    /// Only a channel's first subscribe is refused; a later one would be accepted.
    once: bool,
    /// Refusals are not sent yet.
    held: bool,
    /// The listed market's YES price rises: its best bid from 36 to 60 cents, its ask to 70.
    rises: bool,
    /// Index messages arrive but cannot be read.
    index_unreadable: bool,
    /// A closed market's final result, as (ticker, close time).
    result: Option<(String, String)>,
    /// That result is not out yet.
    unpublished: bool,
    /// Market reads succeed and list these, as (number, opening in UTC ms); none in a closure.
    markets: Option<Vec<(u32, i64)>>,
    /// The list of markets arrives but cannot be read.
    list_unreadable: bool,
    /// Market reads get no answer.
    reads_hang: bool,
    /// One lifecycle message, about another market, never arrives.
    lifecycle_gap: bool,
}
const INDEX: &str = "cfbenchmarks_value";
const TRADES: &str = "trade";
/// A local Kalshi for one series, and what it was asked in order: `connected`, each channel
/// subscribed to, each other command's action, `refused <channel> <code>` for each refusal sent,
/// and `listed <n>` for each list of n markets it answered with.
struct Exchange {
    address: std::net::SocketAddr,
    trouble: Arc<watch::Sender<Trouble>>,
    asked: Arc<std::sync::Mutex<Vec<String>>>,
}
impl Exchange {
    async fn start(trouble: Trouble) -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let trouble = Arc::new(watch::channel(trouble).0);
        let asked = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (now, seen) = (trouble.clone(), asked.clone());
        // Ends with the test's own runtime.
        drop(tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                drop(tokio::spawn(Self::serve(
                    socket,
                    now.subscribe(),
                    seen.clone(),
                )));
            }
        }));
        Self {
            address,
            trouble,
            asked,
        }
    }
    fn set(&self, change: impl FnOnce(&mut Trouble)) {
        self.trouble.send_modify(change);
    }
    async fn serve(
        mut socket: tokio::net::TcpStream,
        mut trouble: watch::Receiver<Trouble>,
        asked: Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        use futures_util::{SinkExt, StreamExt};
        use tokio::io::AsyncWriteExt;
        use tokio_tungstenite::tungstenite::Message;
        let now = trouble.borrow_and_update().clone();
        if now.down {
            return;
        }
        let mut peek = [0; 4096];
        let n = socket.peek(&mut peek).await.unwrap_or(0);
        let request = String::from_utf8_lossy(&peek[..n]).into_owned();
        let path = request.split_whitespace().nth(1).unwrap_or_default();
        let live = path == "/trade-api/ws/v2";
        let failed = if live { now.handshake } else { now.reads };
        if !live && now.reads_hang {
            return std::future::pending().await;
        }
        if !live || failed.is_some() {
            let detail = path.split_once("/markets/").map(|(_, ticker)| ticker);
            let at = now_ms();
            let rows = now.markets.map(|markets| {
                markets.into_iter().filter(|(_, open)| at < open + 900_000).map(|(n, open)| {
                    let status = if open <= at { "active" } else { "initialized" };
                    let [open, close] = [open, open + 900_000].map(source::utc_text);
                    (format!("KXBTC15M-{n}"), format!(r#"{{"ticker":"KXBTC15M-{n}","event_ticker":"KXBTC15M-E{n}","open_time":"{open}","close_time":"{close}","status":"{status}"}}"#))
                }).collect::<Vec<_>>()
            });
            let body = match (now.result, rows) {
                (Some((ticker, close)), _) if detail == Some(&ticker) => {
                    let (status, result) = if now.unpublished {
                        ("closed", "")
                    } else {
                        ("finalized", "yes")
                    };
                    format!(
                        r#"{{"market":{{"ticker":"{ticker}","close_time":"{close}","status":"{status}","result":"{result}"}}}}"#
                    )
                }
                (_, Some(rows)) if path.ends_with("/exchange/status") => {
                    // As Kalshi answered in its closure of 31 December 2026.
                    let trading = rows.iter().any(|(_, row)| row.contains("active"));
                    format!(r#"{{"exchange_active":true,"trading_active":{trading}}}"#)
                }
                (_, Some(_)) if path.contains("/series/") => {
                    r#"{"series":{"ticker":"KXBTC15M"}}"#.into()
                }
                (_, Some(_)) if path.contains("/markets?") && now.list_unreadable => {
                    r#"{"markets":7}"#.into()
                }
                (_, Some(rows)) if path.contains("/markets?") => {
                    if failed.is_none() {
                        asked.lock().unwrap().push(format!("listed {}", rows.len()));
                    }
                    let rows: Vec<_> = rows.into_iter().map(|(_, row)| row).collect();
                    format!(r#"{{"markets":[{}],"cursor":""}}"#, rows.join(","))
                }
                (_, Some(rows)) if rows.iter().any(|(ticker, _)| detail == Some(ticker)) => {
                    let row = rows.into_iter().find(|(ticker, _)| detail == Some(ticker));
                    format!(r#"{{"market":{}}}"#, row.unwrap().1)
                }
                // The fixture's markets stay: no market read replaces them.
                _ => r#"{"exchange_active":false}"#.into(),
            };
            let status = failed.unwrap_or("200 OK");
            let reply = format!(
                "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = socket.write_all(reply.as_bytes()).await;
            return;
        }
        let Ok(mut socket) = tokio_tungstenite::accept_async(socket).await else {
            return;
        };
        asked.lock().unwrap().push("connected".into());
        let mut tick = tokio::time::interval(Duration::from_millis(200));
        let (mut open, mut seq) = ([false; 5], [0_u64; 5]);
        let (mut refusals, mut rose, mut skipped) = (Vec::new(), false, false);
        let mut quoted = String::from("KXBTC15M-0");
        loop {
            let mut frames = Vec::new();
            let mut next = |sid: usize| {
                seq[sid] += 1;
                seq[sid]
            };
            tokio::select! {
                changed = trouble.changed() => if changed.is_err() || trouble.borrow().down { return },
                _ = tick.tick() => {
                    // The socket is never silent, so only a test ends it.
                    if socket.send(Message::Ping(Default::default())).await.is_err() { return }
                    if open[1] {
                        frames.push(format!(r#"{{"type":"orderbook_delta","sid":1,"seq":{},"msg":{{"market_ticker":"{quoted}","side":"yes","price_dollars":"0.10","delta_fp":"1"}}}}"#, next(1)));
                        if trouble.borrow().rises && !std::mem::replace(&mut rose, true) {
                            for (side, price, change) in [("no", "0.64", "-1"), ("no", "0.30", "1"), ("yes", "0.60", "1")] {
                                frames.push(format!(r#"{{"type":"orderbook_delta","sid":1,"seq":{},"msg":{{"market_ticker":"KXBTC15M-0","side":"{side}","price_dollars":"{price}","delta_fp":"{change}"}}}}"#, next(1)));
                            }
                        }
                    }
                    if open[4] && trouble.borrow().lifecycle_gap && !std::mem::replace(&mut skipped, true) {
                        for seq in [1, 3] {
                            frames.push(format!(r#"{{"type":"market_lifecycle_v2","sid":4,"seq":{seq},"msg":{{"market_ticker":"KXBTC15M-OTHER"}}}}"#));
                        }
                    }
                    if open[2] {
                        let n = next(2);
                        frames.push(format!(r#"{{"type":"trade","sid":2,"seq":{n},"msg":{{"market_ticker":"KXBTC15M-0","trade_id":"t{n}","ts_ms":1,"yes_price_dollars":"0.40","no_price_dollars":"0.60"}}}}"#));
                    }
                    if open[3] {
                        let id = if trouble.borrow().index_unreadable { "ETHUSD_RTI" } else { "BRTI" };
                        let n = next(3);
                        frames.push(format!(r#"{{"type":"cfbenchmarks_value","sid":3,"seq":{n},"msg":{{"index_id":"BRTI","data":"{{\"id\":\"{id}\",\"time\":{n},\"value\":\"68000.12\"}}"}}}}"#));
                    }
                }
                message = socket.next() => match message {
                    Some(Ok(Message::Text(text))) => {
                        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
                        if value["cmd"] == "subscribe" {
                            let channel = value["params"]["channels"][0].as_str().unwrap().to_owned();
                            let sid = match channel.as_str() {
                                "orderbook_delta" => 1,
                                TRADES => 2,
                                INDEX => 3,
                                _ => 4,
                            };
                            let again = asked.lock().unwrap().contains(&channel);
                            let refusal = {
                                let now = trouble.borrow();
                                let mut refused = now.refused.iter().filter(|_| !(now.once && again));
                                refused.find(|(c, _)| *c == channel).copied()
                            };
                            if let Some((_, code)) = refusal {
                                refusals.push((value["id"].clone(), channel.clone(), code));
                            } else {
                                frames.push(format!(r#"{{"type":"subscribed","msg":{{"sid":{sid},"channel":"{channel}"}}}}"#));
                                open[sid] = sid != 3;
                                if sid == 1 {
                                    quoted = value["params"]["market_tickers"][0].as_str().unwrap().into();
                                    for market in value["params"]["market_tickers"].as_array().unwrap() {
                                        frames.push(book_frame(next(1), market.as_str().unwrap(), r#"[["0.36","1"]]"#, r#"[["0.64","1"]]"#));
                                    }
                                }
                            }
                            asked.lock().unwrap().push(channel);
                        } else {
                            let action = value["params"]["action"].as_str().unwrap_or("other");
                            if action == "indexlist" {
                                frames.push(brti_index_list(next(3), true));
                                open[3] = true;
                            } else if let Some(sid) = value["params"]["sid"].as_u64() {
                                frames.push(format!(r#"{{"type":"ok","id":{},"sid":{sid},"seq":{},"msg":{{}}}}"#, value["id"], next(sid as usize)));
                            }
                            if value["params"]["sid"] == 1 && ["add_markets", "get_snapshot"].contains(&action) {
                                quoted = value["params"]["market_tickers"][0].as_str().unwrap().into();
                                for market in value["params"]["market_tickers"].as_array().unwrap() {
                                    frames.push(book_frame(next(1), market.as_str().unwrap(), r#"[["0.36","1"]]"#, r#"[["0.64","1"]]"#));
                                }
                            }
                            asked.lock().unwrap().push(action.into());
                        }
                    }
                    Some(Ok(_)) => (),
                    _ => return,
                }
            }
            if !trouble.borrow().held {
                for (id, channel, code) in refusals.drain(..) {
                    frames.push(format!(
                        r#"{{"type":"error","id":{id},"msg":{{"code":{code},"msg":"refused"}}}}"#
                    ));
                    asked
                        .lock()
                        .unwrap()
                        .push(format!("refused {channel} {code}"));
                }
            }
            for frame in frames {
                if socket.send(Message::Text(frame.into())).await.is_err() {
                    return;
                }
            }
        }
    }
    /// The feed one process opens on this Kalshi, with its two fixture markets listed.
    fn feed(&self, dir: &std::path::Path) -> Arc<crate::SourceFeed> {
        tokio::task::block_in_place(|| self.open(dir, None, true))
    }
    /// The same with one market only, opening `opens_ms` from now.
    fn feed_before_an_opening(
        &self,
        dir: &std::path::Path,
        opens_ms: i64,
    ) -> Arc<crate::SourceFeed> {
        tokio::task::block_in_place(|| self.open(dir, Some(opens_ms), false))
    }
    /// The same with no market but those Kalshi lists.
    fn feed_of_listed(&self, dir: &std::path::Path) -> Arc<crate::SourceFeed> {
        tokio::task::block_in_place(|| self.open(dir, None, false))
    }
    fn open(
        &self,
        dir: &std::path::Path,
        opens_ms: Option<i64>,
        fixtures: bool,
    ) -> Arc<crate::SourceFeed> {
        use crate::provider_credential::{EnvFileSource, FileEnvStore};
        let pem = dir.join("key.pem");
        std::fs::write(&pem, ed_pem()).unwrap();
        let key = EnvFileSource {
            key_id: Some("synthetic".into()),
            private_key_path: Some(pem),
        };
        let store = FileEnvStore::with_sources(EnvFileSource::default(), key);
        let feed = crate::SourceFeed::open(Environment::Demo, store).unwrap();
        let series: &'static metten_engine::strategy::MarketSeries = Default::default();
        let mut own = crate::SeriesFeed::new(Environment::Demo, series).unwrap();
        own.transport = Arc::new(transport::Transport::controlled(self.address));
        let mut worker =
            SourceWorker::prepare_display(own.transport.memory().clone(), series).unwrap();
        // Before it starts: this peer's handshake is so quick that a source enabled just after it
        // could miss the subscribes of the new connection.
        worker.membership([true, true, false, false], 0).unwrap();
        if let Some(open_ms) = opens_ms {
            let market = metten_engine::strategy::MarketDescriptor {
                series_id: series.ticker.into(),
                market_id: "KXBTC15M-0".into(),
                contract_id: "contract-0".into(),
                open_ms,
                close_ms: open_ms + 900_000,
            };
            let token = worker.tokens()[metten_engine::sources::Stream::Metadata as usize];
            worker
                .install_markets(&[market], token, 0, |_| Ok(()))
                .unwrap();
        }
        let handle = own
            .coordinator
            .lock()
            .unwrap()
            .start_sources(worker)
            .unwrap();
        if fixtures {
            handle.prepare_fixture_markets().unwrap();
        }
        *own.source_handle.lock().unwrap() = Some(handle);
        let mut feeds = feed.series.lock().unwrap();
        feeds.insert(series.ticker, Arc::new(own));
        drop(feeds);
        Arc::new(feed)
    }
}
/// A strategy reading the YES ask and `extra`, in the order given.
fn reading(sources: &[&str]) -> String {
    let inputs: Vec<_> = sources
        .iter()
        .map(|source| match *source {
            INDEX => serde_json::json!({"id":"index","source":"brti","instrument":"btc_usd","field":"index_value","unit":"usd_per_btc"}),
            TRADES => serde_json::json!({"id":"trade","source":"kalshi","instrument":"current_contract","field":"last_trade","unit":"contract_cents","side":"yes"}),
            _ => serde_json::json!({"id":"yes_ask","source":"kalshi","instrument":"current_contract","field":"buyable_ask","unit":"contract_cents","side":"yes"}),
        })
        .collect();
    let conditions: Vec<_> = inputs
        .iter()
        .map(|i| serde_json::json!({"type":"compare","left":{"reference":i["id"]},"comparison":"at_least","right":{"value":"1","unit":i["unit"]}}))
        .collect();
    serde_json::json!({"format":2,"name":"Outage","inputs":inputs,
        "purchase_options":[{"id":"buy","side":{"type":"fixed","side":"yes"},"when":{"type":"all","conditions":conditions}}]})
    .to_string()
}
const BOOK: &str = "book";
/// One bot's folder, its one strategy, and each start's end: how long it took, and its error.
struct Bot {
    dir: tempfile::TempDir,
    ends: Vec<(Duration, Option<String>)>,
}
impl Bot {
    fn new(strategy: &str) -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("strategies")).unwrap();
        std::fs::write(dir.path().join("strategies/one.json"), strategy).unwrap();
        std::fs::write(
            dir.path().join("settings.json"),
            include_str!("../../../../examples/paper-settings.example.json"),
        )
        .unwrap();
        Self {
            dir,
            ends: Vec::new(),
        }
    }
    /// The strategy's own folder in the arena's workspace.
    fn workspace(&self) -> std::path::PathBuf {
        let path = self.dir.path().join("data/arena/one");
        std::fs::create_dir_all(&path).unwrap();
        path
    }
    fn stop_file(&self) -> std::path::PathBuf {
        self.dir.path().join("data/stop-after-market")
    }
    /// One process: a live arena on `feed`, told to stop as soon as its run has started. Whether
    /// one did.
    async fn arena(&mut self, feed: Arc<crate::SourceFeed>) -> bool {
        let dir = self.dir.path().to_owned();
        let began = Instant::now();
        let (card, started) = tokio::task::spawn_blocking(move || {
            let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let started = Arc::new(std::sync::atomic::AtomicBool::new(false));
            let (done, seen) = (stop.clone(), started.clone());
            let card = crate::arena::run_live_arena(
                &dir.join("data"),
                &dir.join("strategies"),
                &dir.join("settings.json"),
                feed.clone(),
                stop,
                None,
                Some(Box::new(move |control| {
                    drop(std::thread::spawn(move || {
                        while !done.load(Ordering::SeqCst) && Arc::strong_count(&control) > 1 {
                            if control.scorecard().strategies[0].control_state == "waiting" {
                                seen.store(true, Ordering::SeqCst);
                                done.store(true, Ordering::SeqCst);
                            }
                            std::thread::sleep(Duration::from_millis(20));
                        }
                    }));
                })),
            );
            feed.shutdown().unwrap();
            (card.unwrap(), started.load(Ordering::SeqCst))
        })
        .await
        .unwrap();
        if !card.failed() {
            crate::paper::finished(&self.dir.path().join("data")).unwrap();
        }
        let error = card.strategies[0].error.clone();
        self.ends.push((began.elapsed(), error));
        started
    }
    /// Starts the bot as `restart: on-failure:3` does: again after each error, four times at most.
    /// Whether a run started.
    async fn docker(&mut self, exchange: &Exchange) -> bool {
        while self.ends.len() < 4 {
            let feed = exchange.feed(self.dir.path());
            let started = self.arena(feed).await;
            if started || self.ends.last().unwrap().1.is_none() {
                println!("starts: {:?}", self.ends);
                return started;
            }
        }
        println!("starts: {:?}", self.ends);
        false
    }
    /// No failed start gave up before main's limit for a source that does not arrive.
    fn waited_the_limit(&self) {
        for (took, error) in &self.ends {
            assert!(error.is_none() || *took >= LIMIT, "{:?}", self.ends);
        }
    }
}
const LIMIT: Duration = crate::paper::LATE_LIMIT;
/// Two thirds of the limit: 40 s of the 60 s in production.
fn brief() -> Duration {
    LIMIT * 2 / 3
}
/// Ends `exchange`'s trouble after `time`.
fn recovers_after(exchange: &Exchange, time: Duration) {
    let trouble = exchange.trouble.clone();
    drop(tokio::spawn(async move {
        tokio::time::sleep(time).await;
        trouble.send_modify(|t| {
            let result = t.result.take();
            *t = Trouble {
                result,
                ..Trouble::default()
            };
        });
    }));
}
/// Connects what the arena will, before it starts.
fn connect(feed: &crate::SourceFeed, sources: &[&str]) {
    use metten_engine::strategy::Source;
    tokio::task::block_in_place(|| {
        for source in sources {
            let source = if *source == INDEX {
                Source::Brti
            } else {
                Source::Kalshi
            };
            feed.connect_source(Default::default(), source).unwrap();
        }
    });
}
/// Long enough for the first connection attempt to have failed: only then is an outage known, 10 s
/// into the 60 s of production but past the limit of a test build.
const OUTAGE_KNOWN: Duration = Duration::from_secs(11);

/// Issue #142: Kalshi cannot be reached when the bot starts, for longer than a start waits for
/// anything else. The one process waits, connects again and starts its run.
async fn waits_out_an_outage(sources: &[&str]) {
    let exchange = Exchange::start(Trouble {
        down: true,
        ..Trouble::default()
    })
    .await;
    let mut bot = Bot::new(&reading(sources));
    let feed = exchange.feed(bot.dir.path());
    connect(&feed, sources);
    tokio::time::sleep(OUTAGE_KNOWN).await;
    recovers_after(&exchange, LIMIT * 5 / 4);
    assert!(bot.arena(feed).await, "{sources:?}: {:?}", bot.ends);
    assert_eq!(bot.ends[0].1, None);
    assert!(bot.ends[0].0 > LIMIT);
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_waits_out_an_outage_and_begins_without_a_restart() {
    waits_out_an_outage(&[BOOK]).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_that_reads_the_index_waits_out_an_outage() {
    waits_out_an_outage(&[INDEX, BOOK]).await;
}
/// The same for a connection that is dropped while a start waits, and for one that Kalshi answers
/// with a server error or too many requests.
async fn waits_out_a_drop(handshake: Option<&'static str>) {
    let exchange = Exchange::start(Trouble::default()).await;
    let mut bot = Bot::new(&reading(&[BOOK]));
    let feed = exchange.feed(bot.dir.path());
    connect(&feed, &[BOOK]);
    tokio::time::sleep(Duration::from_secs(1)).await;
    exchange.set(|t| t.down = true);
    tokio::time::sleep(Duration::from_millis(300)).await;
    exchange.set(|t| {
        t.down = handshake.is_none();
        t.handshake = handshake;
    });
    // It asks again 5 and 15 s after the drop.
    recovers_after(&exchange, LIMIT * 5 / 4);
    assert!(bot.arena(feed).await, "{handshake:?}: {:?}", bot.ends);
    assert_eq!(bot.ends[0].1, None);
    assert!(bot.ends[0].0 > LIMIT);
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_waits_out_a_dropped_connection() {
    waits_out_a_drop(None).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_waits_out_a_server_error() {
    waits_out_a_drop(Some("503 Down")).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_waits_out_too_many_requests() {
    waits_out_a_drop(Some("429 Too Many Requests")).await;
}
/// Issue #142: the stop file ends that wait without an error, so Docker does not start the bot
/// again, and the file is still there. With an old holding too.
async fn a_stop_ends_the_start_for_good(holding: bool) {
    let exchange = Exchange::start(Trouble {
        down: true,
        ..Trouble::default()
    })
    .await;
    let mut bot = Bot::new(&reading(&[BOOK]));
    if holding {
        bot.leave_a_holding();
    }
    let feed = exchange.feed(bot.dir.path());
    connect(&feed, &[BOOK]);
    tokio::time::sleep(OUTAGE_KNOWN).await;
    let stop = bot.stop_file();
    let touched = tokio::spawn(async move {
        tokio::time::sleep(LIMIT * 3 / 2).await;
        std::fs::write(stop, "").unwrap();
    });
    assert!(!bot.arena(feed).await);
    assert_eq!(bot.ends[0].1, None, "holding {holding}");
    touched.await.unwrap();
    assert!(bot.stop_file().exists());
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_during_an_outage_ends_the_start_for_good() {
    a_stop_ends_the_start_for_good(false).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_during_an_outage_with_an_old_holding_ends_the_start_for_good() {
    a_stop_ends_the_start_for_good(true).await;
}
/// A bad key still ends a start that has already waited in an outage.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_bad_key_after_an_outage_still_ends_the_start() {
    let exchange = Exchange::start(Trouble {
        down: true,
        ..Trouble::default()
    })
    .await;
    let mut bot = Bot::new(&reading(&[BOOK]));
    let feed = exchange.feed(bot.dir.path());
    connect(&feed, &[BOOK]);
    tokio::time::sleep(OUTAGE_KNOWN).await;
    exchange.set(|t| {
        t.down = false;
        t.handshake = Some("401 Unauthorized");
    });
    assert!(!bot.arena(feed).await);
    let error = bot.ends[0].1.clone().unwrap();
    assert!(error.contains("kalshi access refused"), "{error}");
}
/// Issue #142: an old holding outlasts an outage longer than its limit, settles once Kalshi is
/// back, and the new run starts, all in one process.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_old_holding_outlasts_an_outage_longer_than_its_limit() {
    let mut bot = Bot::new(&reading(&[BOOK]));
    let result = bot.leave_a_holding();
    let exchange = Exchange::start(Trouble {
        down: true,
        result: Some(result),
        ..Trouble::default()
    })
    .await;
    recovers_after(
        &exchange,
        crate::paper::GO_SETTLE_LIMIT + Duration::from_secs(3),
    );
    let feed = exchange.feed(bot.dir.path());
    assert!(bot.arena(feed).await, "{:?}", bot.ends);
    assert_eq!(bot.ends[0].1, None);
    bot.settled();
}
impl Bot {
    /// Run 1 stopped with an unsettled holding: its market and close time, for its result.
    fn leave_a_holding(&self) -> (String, String) {
        let (ticker, close) = crate::paper::tests::leave_a_holding(&self.workspace());
        (ticker, source::utc_text(close))
    }
    /// Run 1's holding is settled and a run after it started.
    fn settled(&self) {
        let engine = metten_engine::Engine::open(self.workspace().join("session.sqlite")).unwrap();
        assert!(!engine.paper_summary(1).unwrap().pending_holdings);
        assert_ne!(engine.paper_latest().unwrap().unwrap().run_id, "1");
    }
}

// The rest behaves as before #142: Kalshi answers but refuses, so a start still ends at its limit
// and Docker's restarts recover it. Each of these passes on the code before that fix.

/// Runs `sources` through `trouble` for two thirds of the limit, right away or just after an
/// outage: Docker's four starts are enough, and each waited the whole limit.
async fn recovers_with_docker(sources: &[&str], trouble: Trouble, after_an_outage: bool) {
    let exchange = Exchange::start(trouble).await;
    let mut bot = Bot::new(&reading(sources));
    if after_an_outage {
        let trouble = exchange.trouble.borrow().clone();
        exchange.set(|t| *t = Trouble::default());
        let feed = exchange.feed(bot.dir.path());
        connect(&feed, sources);
        tokio::time::sleep(Duration::from_secs(1)).await;
        exchange.set(|t| t.down = true);
        tokio::time::sleep(Duration::from_secs(1)).await;
        exchange.set(|t| *t = trouble);
        // It connects again 5 s after the drop; the trouble lasts from then on.
        recovers_after(&exchange, Duration::from_secs(5) + brief());
        if bot.arena(feed).await {
            return;
        }
    } else {
        recovers_after(&exchange, brief());
    }
    assert!(bot.docker(&exchange).await, "{:?}", bot.ends);
    bot.waited_the_limit();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refused_market_reads_and_a_refused_index_recover_with_docker() {
    let trouble = Trouble {
        reads: Some("403 Forbidden"),
        refused: vec![(INDEX, 9)],
        ..Trouble::default()
    };
    recovers_with_docker(&[INDEX, BOOK], trouble, false).await;
}
/// A code 9 on the index or trades, or an unreadable index, now and right after an outage.
async fn a_blocked_stream_recovers(stream: &'static str, unreadable: bool, after_an_outage: bool) {
    let trouble = Trouble {
        refused: if unreadable {
            vec![]
        } else {
            vec![(stream, 9)]
        },
        index_unreadable: unreadable,
        ..Trouble::default()
    };
    recovers_with_docker(&[stream, BOOK], trouble, after_an_outage).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_index_recovers_with_docker() {
    a_blocked_stream_recovers(INDEX, false, false).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_index_after_an_outage_recovers_with_docker() {
    a_blocked_stream_recovers(INDEX, false, true).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refused_trades_recovers_with_docker() {
    a_blocked_stream_recovers(TRADES, false, false).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refused_trades_after_an_outage_recovers_with_docker() {
    a_blocked_stream_recovers(TRADES, false, true).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unreadable_index_recovers_with_docker() {
    a_blocked_stream_recovers(INDEX, true, false).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unreadable_index_after_an_outage_recovers_with_docker() {
    a_blocked_stream_recovers(INDEX, true, true).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refused_market_reads_recover_with_docker() {
    let trouble = Trouble {
        reads: Some("403 Forbidden"),
        ..Trouble::default()
    };
    recovers_with_docker(&[BOOK], trouble, false).await;
}
/// With an old holding: market reads refused, or the connection's key refused, for a while.
async fn an_old_holding_settles(reads: Option<&'static str>, handshake: Option<&'static str>) {
    let mut bot = Bot::new(&reading(&[BOOK]));
    let result = bot.leave_a_holding();
    let exchange = Exchange::start(Trouble {
        reads,
        handshake,
        result: Some(result),
        ..Trouble::default()
    })
    .await;
    recovers_after(&exchange, brief());
    assert!(bot.docker(&exchange).await, "{reads:?} {handshake:?}");
    assert!(bot.ends.len() <= 2, "{:?}", bot.ends);
    bot.settled();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_old_holding_settles_after_refused_market_reads() {
    an_old_holding_settles(Some("403 Forbidden"), None).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_old_holding_settles_after_a_refused_key() {
    an_old_holding_settles(None, Some("401 Unauthorized")).await;
}
/// A refusal that never ends uses Docker's starts and stops the bot, whatever the network does
/// around it: a stream refused on a steady connection, a drop after which nothing connects again
/// because access to everything was refused, and a subscription Kalshi ends every time (code 10).
async fn a_lasting_refusal_ends_each_start(
    reads: Option<&'static str>,
    refused: Vec<(&'static str, u32)>,
    drops: bool,
) {
    let exchange = Exchange::start(Trouble {
        reads,
        refused,
        ..Trouble::default()
    })
    .await;
    let mut bot = Bot::new(&reading(&[INDEX, BOOK]));
    for _ in 0..2 {
        let feed = exchange.feed(bot.dir.path());
        if drops {
            let trouble = exchange.trouble.clone();
            drop(tokio::spawn(async move {
                // Requests go out one a second: all have been refused by then.
                for (wait, down) in [(5_500, true), (500, false)] {
                    tokio::time::sleep(Duration::from_millis(wait)).await;
                    trouble.send_modify(|t| t.down = down);
                }
            }));
        }
        let ended = tokio::time::timeout(LIMIT * 4, bot.arena(feed)).await;
        assert!(!ended.expect("the start waits for ever"));
    }
    bot.waited_the_limit();
    let error = bot.ends[1].1.clone().unwrap();
    assert!(error.contains("no usable data from BRTI"), "{error}");
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn lasting_refused_reads_and_index_never_make_a_start_wait_for_ever() {
    a_lasting_refusal_ends_each_start(Some("403 Forbidden"), vec![(INDEX, 9)], false).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_drop_after_everything_is_refused_never_makes_a_start_wait_for_ever() {
    let everything = vec![(INDEX, 9), ("market_lifecycle_v2", 9)];
    a_lasting_refusal_ends_each_start(None, everything, true).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stream_ended_every_time_never_makes_a_start_wait_for_ever() {
    a_lasting_refusal_ends_each_start(None, vec![(INDEX, 10)], false).await;
}
/// Runs `case` for trades and for the index, each refused with 18 and with 27, the first time only
/// and every time: all eight at once.
async fn each_refused_stream<F>(case: fn(&'static str, u32, bool) -> F)
where
    F: std::future::Future<Output = ()> + Send + 'static,
{
    let mut cases = tokio::task::JoinSet::new();
    for channel in [TRADES, INDEX] {
        for code in [18, 27] {
            for once in [true, false] {
                cases.spawn(case(channel, code, once));
            }
        }
    }
    cases.join_all().await;
}
impl Exchange {
    /// Everything this Kalshi was asked, on one connection: `channel` once, which it refused once,
    /// and each other stream once. No second request followed that could drop the connection.
    fn refused_once(&self, channel: &str, code: u32) {
        let refused = format!("refused {channel} {code}");
        let mut expected = vec!["connected", "orderbook_delta", "market_lifecycle_v2"];
        expected.extend([TRADES, INDEX, &refused]);
        if channel != INDEX {
            expected.push("indexlist");
        }
        let asked = self.asked.lock().unwrap();
        let mut asked: Vec<_> = asked.iter().map(String::as_str).collect();
        asked.sort_unstable();
        expected.sort_unstable();
        assert_eq!(asked, expected);
    }
}
/// The book stays usable, read every 20 ms, while and after another stream is refused.
async fn the_book_stays(channel: &'static str, code: u32, once: bool) {
    let exchange = Exchange::start(Trouble {
        refused: vec![(channel, code)],
        once,
        ..Trouble::default()
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let feed = exchange.feed(dir.path());
    connect(&feed, &[BOOK, INDEX]);
    let observe = feed.observe(Default::default());
    let needs = metten_engine::strategy::ValidatedStrategy::parse(&reading(&[BOOK]))
        .unwrap()
        .source_requirements();
    let missing =
        || observe(None).is_none_or(|f| crate::paper::missing_go_source(&f, &needs).is_some());
    tokio::time::timeout(Duration::from_secs(30), async {
        while missing() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    // Requests go out one a second, so the refusal comes in the first three.
    let (watched, mut usable) = (Instant::now(), Instant::now());
    while watched.elapsed() < Duration::from_secs(12) {
        // A deferred read says nothing yet: a message is still being taken in.
        if let Some(frame) = observe(None).filter(|f| !f.deferred) {
            let mut values = frame.seeds.iter().flat_map(|(_, _, values)| values);
            let ask = values.any(|v| v.field == "buyable_ask");
            assert!(frame.open[0] && ask, "{channel} {code} once {once}");
            // A read that a newer message has overtaken leaves out when the book was last heard.
            if crate::paper::missing_go_source(&frame, &needs).is_none() {
                usable = Instant::now();
            }
        }
        assert!(
            usable.elapsed() < Duration::from_secs(2),
            "{channel} {code} once {once}"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    exchange.refused_once(channel, code);
    tokio::task::spawn_blocking(move || feed.shutdown().unwrap())
        .await
        .unwrap();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stream_refused_with_18_or_27_is_asked_once_and_the_book_stays() {
    each_refused_stream(the_book_stays).await;
}
/// A paper run buys at a market's opening, and only then is the other stream refused. It keeps
/// running with its position, still reads the book 8 s later, and sells on the rise it shows.
async fn a_run_keeps_its_position(channel: &'static str, code: u32, once: bool) {
    let exchange = Exchange::start(Trouble {
        refused: vec![(channel, code)],
        once,
        held: true,
        ..Trouble::default()
    })
    .await;
    let mut strategy: serde_json::Value = serde_json::from_str(&reading(&[BOOK])).unwrap();
    let inputs = strategy["inputs"].as_array_mut().unwrap();
    inputs.push(serde_json::json!({"id":"held_bid","source":"kalshi","instrument":"current_contract","field":"bid","unit":"contract_cents","side":"selected_side"}));
    strategy["exits"] = serde_json::json!([{"id":"take_profit","when":{"type":"compare","left":{"reference":"position_gain"},"comparison":"at_least","right":{"value":"3","unit":"contract_cents"}}}]);
    let bot = Bot::new(&strategy.to_string());
    // Time to start before the opening, and to buy before an unanswered request ends the
    // connection: the first of these streams is asked for after 1 s, and has 5 s to answer.
    let feed = exchange.feed_before_an_opening(bot.dir.path(), 4_000);
    let runs = tokio::task::spawn_blocking(move || {
        let files = ["strategies/one.json", "settings.json"].map(|f| bot.dir.path().join(f));
        let engine = metten_engine::Engine::open(bot.dir.path().join("run.sqlite")).unwrap();
        let engine = Ok(Arc::new(engine));
        let run = engine.as_ref().unwrap();
        let mut native = crate::paper::NativePaper::default();
        native.observe = Some(feed.observe(Default::default()));
        let paper = std::sync::Mutex::new(native);
        let (began, mut refused_at) = (Instant::now(), None);
        // Every request of the run passes here, one each 250 ms, so failing one ends it: told to
        // stop, it would wait for its market's close.
        let ended = crate::paper::paper_run(
            bot.dir.path(),
            &engine,
            &files,
            &mut |series, source| feed.connect_source(series, source),
            &|| None,
            &mut |request| {
                let reply = crate::paper::route_request(run, &paper, request);
                let end = |code| Err(metten_engine::paper::Failure::new(code));
                if began.elapsed() > Duration::from_secs(60) {
                    return end("test_timeout");
                }
                let page = run.paper_history(None, None).unwrap();
                let Some(market) = page.markets.first() else {
                    return reply;
                };
                if market.attempt_state.as_deref() == Some("full") && refused_at.is_none() {
                    let asked = exchange.asked.lock().unwrap().join(" ");
                    assert!(asked.contains(channel) && !asked.contains("refused"));
                    exchange.set(|t| t.held = false);
                    refused_at = Some(Instant::now());
                }
                if refused_at.is_some_and(|at| at.elapsed() > Duration::from_secs(8)) {
                    exchange.set(|t| t.rises = true);
                } else {
                    assert!(market.exit.is_none());
                }
                match &market.exit {
                    Some(_) => end("test_sold"),
                    None => reply,
                }
            },
        );
        let deadline = std::time::Instant::now() + SHUTDOWN;
        assert!(crate::paper::NativePaper::stop_owner(&paper, deadline));
        feed.shutdown().unwrap();
        let what = format!("{channel} {code} once {once}");
        assert_eq!(ended.unwrap_err(), "paper run 1: test_sold", "{what}");
        exchange.refused_once(channel, code);
        let summary = run.paper_latest().unwrap().unwrap();
        assert_eq!(
            (summary.run_id.as_str(), summary.error_code),
            ("1", None),
            "{what}"
        );
        let market = &run.paper_history(None, None).unwrap().markets[0];
        let exit = market.exit.as_ref().unwrap();
        assert_eq!(market.price.as_deref(), Some("36000000"), "{what}");
        assert_eq!(
            (exit.rule_id.as_str(), exit.price.as_str()),
            ("take_profit", "60000000"),
            "{what}"
        );
    });
    runs.await.unwrap();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_keeps_its_position_when_a_stream_is_refused_with_18_or_27() {
    each_refused_stream(a_run_keeps_its_position).await;
}

// Kalshi's weekly closure: it answers, and lists no market for hours.

fn now_ms() -> i64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    now.unwrap().as_millis() as i64
}
/// `ms` from now, on a whole second as Kalshi's times are.
fn second_in(ms: i64) -> i64 {
    (now_ms() + ms) / 1000 * 1000
}
/// Kalshi answers every read, and lists no market.
fn closure() -> Trouble {
    Trouble {
        markets: Some(vec![]),
        ..Trouble::default()
    }
}
impl Exchange {
    /// How many times it answered that no market is listed.
    fn listed_none(&self) -> usize {
        let asked = self.asked.lock().unwrap();
        asked.iter().filter(|a| *a == "listed 0").count()
    }
    /// Lists a market again after `time`, 3 s before it opens.
    fn reopens_after(&self, time: Duration) {
        let trouble = self.trouble.clone();
        drop(tokio::spawn(async move {
            tokio::time::sleep(time).await;
            trouble.send_modify(|t| t.markets = Some(vec![(5, second_in(4_000))]));
        }));
    }
}
/// A first start in a closure longer than its limit waits, and begins once a market is listed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_waits_out_a_closure() {
    let exchange = Exchange::start(closure()).await;
    let mut bot = Bot::new(&reading(&[INDEX, BOOK]));
    let feed = exchange.feed_of_listed(bot.dir.path());
    exchange.reopens_after(LIMIT * 5 / 2);
    assert!(bot.arena(feed).await, "{:?}", bot.ends);
    assert_eq!(bot.ends[0].1, None);
    assert!(bot.ends[0].0 > LIMIT * 5 / 2);
    assert!(exchange.listed_none() > 5);
}
/// The stop file ends that wait without an error and stays, with an unsettled old holding too.
async fn a_stop_ends_the_wait_in_a_closure(holding: bool) {
    let mut bot = Bot::new(&reading(&[BOOK]));
    let exchange = Exchange::start(Trouble {
        result: holding.then(|| bot.leave_a_holding()),
        unpublished: true,
        ..closure()
    })
    .await;
    let feed = exchange.feed_of_listed(bot.dir.path());
    let stop = bot.stop_file();
    let touched = tokio::spawn(async move {
        tokio::time::sleep(LIMIT * 5 / 2).await;
        std::fs::write(stop, "").unwrap();
    });
    assert!(!bot.arena(feed).await);
    assert_eq!(bot.ends[0].1, None, "holding {holding}");
    touched.await.unwrap();
    assert!(bot.stop_file().exists());
    assert!(exchange.listed_none() > 5);
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_in_a_closure_ends_the_start_for_good() {
    a_stop_ends_the_wait_in_a_closure(false).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_in_a_closure_with_an_old_holding_ends_the_start_for_good() {
    a_stop_ends_the_wait_in_a_closure(true).await;
}
/// An old holding in a closure: its result is out at once or only after the holding's own limit.
/// Either way it settles and one start begins the new run once a market is listed.
async fn an_old_holding_in_a_closure(published_after: Duration) {
    let mut bot = Bot::new(&reading(&[BOOK]));
    let exchange = Exchange::start(Trouble {
        result: Some(bot.leave_a_holding()),
        unpublished: true,
        ..closure()
    })
    .await;
    let feed = exchange.feed_of_listed(bot.dir.path());
    let trouble = exchange.trouble.clone();
    drop(tokio::spawn(async move {
        tokio::time::sleep(published_after).await;
        trouble.send_modify(|t| t.unpublished = false);
    }));
    exchange.reopens_after(published_after + LIMIT * 5 / 2);
    assert!(bot.arena(feed).await, "{:?}", bot.ends);
    assert_eq!(bot.ends[0].1, None);
    assert!(exchange.listed_none() > 5);
    bot.settled();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_old_holding_settles_in_a_closure_and_the_start_waits() {
    an_old_holding_in_a_closure(Duration::ZERO).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_old_holding_outlasts_a_closure_longer_than_its_limit() {
    an_old_holding_in_a_closure(crate::paper::GO_SETTLE_LIMIT + Duration::from_secs(5)).await;
}
/// An old holding whose result cannot be read keeps its limit in a closure.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unreadable_result_in_a_closure_still_ends_the_start() {
    let mut bot = Bot::new(&reading(&[BOOK]));
    bot.leave_a_holding();
    let exchange = Exchange::start(closure()).await;
    let feed = exchange.feed_of_listed(bot.dir.path());
    let ended = tokio::time::timeout(crate::paper::GO_SETTLE_LIMIT * 3, bot.arena(feed)).await;
    assert!(!ended.expect("the start waits for ever"));
    let error = bot.ends[0].1.clone().unwrap();
    assert!(error.contains("holding is still pending"), "{error}");
    assert!(exchange.listed_none() > 0);
}
/// A run whose last market closes with none after it. It waits, the same run, for longer than a
/// start's limit; then a stop ends it cleanly, or it buys in the next market listed.
async fn a_run_in_a_closure(stopped: bool) {
    let last = second_in(8_000) - 900_000;
    let exchange = Exchange::start(Trouble {
        markets: Some(vec![(0, last)]),
        ..Trouble::default()
    })
    .await;
    let bot = Bot::new(&reading(&[BOOK]));
    let feed = exchange.feed_of_listed(bot.dir.path());
    let runs = tokio::task::spawn_blocking(move || {
        let files = ["strategies/one.json", "settings.json"].map(|f| bot.dir.path().join(f));
        let stop = bot.dir.path().join(crate::paper::STOP_FILE);
        let engine = metten_engine::Engine::open(bot.dir.path().join("run.sqlite")).unwrap();
        let engine = Ok(Arc::new(engine));
        let run = engine.as_ref().unwrap();
        let mut native = crate::paper::NativePaper::default();
        native.observe = Some(feed.observe(Default::default()));
        let paper = std::sync::Mutex::new(native);
        let (began, mut closed_at, mut over) = (Instant::now(), None, false);
        let ended = crate::paper::paper_run(
            bot.dir.path(),
            &engine,
            &files,
            &mut |series, source| feed.connect_source(series, source),
            &|| None,
            &mut |request| {
                let reply = crate::paper::route_request(run, &paper, request);
                if began.elapsed() > LIMIT * 7 {
                    return Err(metten_engine::paper::Failure::new("test_timeout"));
                }
                let Some(summary) = run.paper_latest().unwrap() else {
                    return reply;
                };
                if closed_at.is_none() && exchange.listed_none() > 0 {
                    closed_at = Some(Instant::now());
                }
                if !over && closed_at.is_some_and(|at| at.elapsed() > LIMIT * 5 / 2) {
                    over = true;
                    assert_eq!(summary.control_state, "waiting");
                    if stopped {
                        std::fs::write(&stop, "").unwrap();
                    } else {
                        // Later than the 5 s in which a request left unanswered ends the connection.
                        let next = second_in(9_000);
                        exchange.set(|t| t.markets = Some(vec![(5, next - 900_000), (6, next)]));
                    }
                }
                let markets = run.paper_history(None, None).unwrap().markets;
                if markets
                    .iter()
                    .any(|m| m.attempt_state.as_deref() == Some("full"))
                {
                    return Err(metten_engine::paper::Failure::new("test_bought"));
                }
                reply
            },
        );
        let deadline = std::time::Instant::now() + SHUTDOWN;
        assert!(crate::paper::NativePaper::stop_owner(&paper, deadline));
        feed.shutdown().unwrap();
        assert!(exchange.listed_none() > 5);
        let asked = exchange.asked.lock().unwrap().join(" ");
        assert_eq!(asked.matches("connected").count(), 1, "{asked}");
        let summary = run.paper_latest().unwrap().unwrap();
        assert_eq!((summary.run_id.as_str(), summary.error_code), ("1", None));
        if stopped {
            ended.unwrap();
            assert_eq!(summary.control_state, "stopped");
            assert!(stop.exists());
        } else {
            assert_eq!(ended.unwrap_err(), "paper run 1: test_bought");
        }
    });
    runs.await.unwrap();
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_run_waits_out_a_closure_and_buys_in_the_next_market() {
    a_run_in_a_closure(false).await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stop_in_a_closure_ends_a_run_for_good() {
    a_run_in_a_closure(true).await;
}
/// What Kalshi refuses or sends unreadable keeps its limit before, during and after a closure.
async fn a_closure_hides_no_refusal(
    first: Trouble,
    then: impl FnOnce(&mut Trouble) + Send + 'static,
    missing: &'static str,
) {
    let exchange = Exchange::start(first).await;
    let mut bot = Bot::new(&reading(&[BOOK, INDEX]));
    let feed = exchange.feed_of_listed(bot.dir.path());
    let trouble = exchange.trouble.clone();
    drop(tokio::spawn(async move {
        tokio::time::sleep(LIMIT).await;
        trouble.send_modify(then);
    }));
    let ended = tokio::time::timeout(LIMIT * 5, bot.arena(feed)).await;
    assert!(!ended.expect("the start waits for ever"));
    let error = bot.ends[0].1.clone().unwrap();
    assert!(
        error.contains(&format!("no usable data from {missing}")),
        "{error}"
    );
}
/// Whichever source it names, the start ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_index_in_a_closure_still_ends_the_start() {
    let first = Trouble {
        refused: vec![(INDEX, 9)],
        ..closure()
    };
    a_closure_hides_no_refusal(first, |_| (), "").await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refused_market_reads_before_a_closure_still_end_the_start() {
    let first = Trouble {
        reads: Some("403 Forbidden"),
        ..closure()
    };
    a_closure_hides_no_refusal(first, |t| t.reads = None, "Kalshi").await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn refused_market_reads_after_a_closure_still_end_the_start() {
    a_closure_hides_no_refusal(closure(), |t| t.reads = Some("403 Forbidden"), "Kalshi").await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_market_reads_after_a_closure_still_end_the_start() {
    a_closure_hides_no_refusal(closure(), |t| t.reads = Some("503 Down"), "Kalshi").await;
}
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_unreadable_market_list_after_a_closure_still_ends_the_start() {
    a_closure_hides_no_refusal(closure(), |t| t.list_unreadable = true, "Kalshi").await;
}
/// Only a market for later is listed, as Kalshi does shortly before it opens again: still a closure.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_start_waits_out_a_closure_that_lists_only_a_future_market() {
    let exchange = Exchange::start(Trouble {
        markets: Some(vec![(5, second_in(20 * 60_000))]),
        ..Trouble::default()
    })
    .await;
    let mut bot = Bot::new(&reading(&[INDEX, BOOK]));
    let feed = exchange.feed_of_listed(bot.dir.path());
    exchange.reopens_after(LIMIT * 5 / 2);
    assert!(bot.arena(feed).await, "{:?}", bot.ends);
    assert_eq!(bot.ends[0].1, None);
    assert!(bot.ends[0].0 > LIMIT * 5 / 2);
    let asked = exchange.asked.lock().unwrap();
    assert!(asked.iter().filter(|a| *a == "listed 1").count() > 5);
}
/// The next frame `wanted` accepts, read every 20 ms for 40 s at most.
async fn seen(observe: &crate::paper::Observe, wanted: impl Fn(&crate::paper::Frame) -> bool) {
    tokio::time::timeout(Duration::from_secs(40), async {
        while !observe(None).is_some_and(|f| !f.deferred && wanted(&f)) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
}
/// A new connection has not read the list yet, so an earlier closure says nothing about it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_closure_does_not_outlive_its_connection() {
    use crate::paper::Outage;
    let exchange = Exchange::start(closure()).await;
    let dir = tempfile::tempdir().unwrap();
    let feed = exchange.feed_of_listed(dir.path());
    connect(&feed, &[BOOK]);
    let observe = feed.observe(Default::default());
    seen(&observe, |f| f.outage == Some(Outage::Closed)).await;
    exchange.set(|t| (t.down, t.reads_hang) = (true, true));
    seen(&observe, |f| !f.open[0]).await;
    exchange.set(|t| t.down = false);
    seen(&observe, |f| f.open[0]).await;
    let opened = Instant::now();
    while opened.elapsed() < Duration::from_secs(2) {
        let frame = observe(None).filter(|f| !f.deferred && f.open[0]);
        assert!(frame.is_none_or(|f| f.outage.is_none()));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let asked = exchange.asked.lock().unwrap().join(" ");
    assert_eq!(asked.matches("connected").count(), 2, "{asked}");
    tokio::task::spawn_blocking(move || feed.shutdown().unwrap())
        .await
        .unwrap();
}
/// A lifecycle message Kalshi numbered but never delivered, through the real connection and worker:
/// the book's counter moves more than the metadata's, which a notice never does, and the book comes
/// back with a new snapshot.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_missed_lifecycle_message_never_looks_like_a_notice() {
    use metten_engine::sources::Stream;
    let opened = second_in(-60_000);
    let exchange = Exchange::start(Trouble {
        markets: Some(vec![(1, opened), (2, opened + 900_000)]),
        ..Trouble::default()
    })
    .await;
    let dir = tempfile::tempdir().unwrap();
    let feed = exchange.feed_of_listed(dir.path());
    connect(&feed, &[BOOK]);
    let observe = feed.observe(Default::default());
    let quoted = |f: &crate::paper::Frame| f.seeds.iter().any(|s| s.1 == Stream::Book as usize);
    let asked = |what: &str| exchange.asked.lock().unwrap().iter().any(|a| a == what);
    let last = std::cell::Cell::new([0; 6]);
    seen(&observe, |f| {
        last.set(f.epochs);
        quoted(f) && asked("market_lifecycle_v2")
    })
    .await;
    let before = last.get();
    exchange.set(|t| t.lifecycle_gap = true);
    seen(&observe, |f| {
        last.set(f.epochs);
        f.epochs[Stream::Metadata as usize] != before[Stream::Metadata as usize]
    })
    .await;
    let moved = |s: Stream| last.get()[s as usize] - before[s as usize];
    assert!(moved(Stream::Book) > moved(Stream::Metadata));
    seen(&observe, quoted).await;
    tokio::task::spawn_blocking(move || feed.shutdown().unwrap())
        .await
        .unwrap();
}
/// An outage says whether something was refused before it: only one after a clean connection starts
/// the limit afresh.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_outage_after_a_refusal_is_told_apart() {
    use crate::paper::Outage;
    for (refused, outage) in [
        (vec![], Outage::Clean),
        (vec![(INDEX, 9)], Outage::AfterRefusal),
        (vec![(INDEX, 18)], Outage::AfterRefusal),
    ] {
        let exchange = Exchange::start(Trouble {
            refused: refused.clone(),
            ..Trouble::default()
        })
        .await;
        let dir = tempfile::tempdir().unwrap();
        let feed = exchange.feed(dir.path());
        connect(&feed, &[INDEX, BOOK]);
        let observe = feed.observe(Default::default());
        // Everything has been asked for, and refused, by then.
        seen(&observe, |f| f.open[0]).await;
        tokio::time::sleep(Duration::from_secs(5)).await;
        exchange.set(|t| t.down = true);
        // Checked on the reading `seen` accepted: one read after it may be deferred and hold nothing.
        let told = std::cell::Cell::new(None);
        seen(&observe, |f| {
            told.set(f.outage);
            f.outage.is_some()
        })
        .await;
        assert_eq!(told.get(), Some(outage), "{refused:?}");
        tokio::task::spawn_blocking(move || feed.shutdown().unwrap())
            .await
            .unwrap();
    }
}

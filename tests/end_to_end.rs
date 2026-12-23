//! End-to-end tests: a real relay server on a local port, a host helper (or a
//! scripted fake host) and viewers talking to it over WebSockets.

use farlink::config::{HostConfig, ServerConfig};
use farlink::host::{HostOptions, run_agent};
use farlink::proto::{AgentMsg, InputEvent, SessionMsg, TileHeader};
use farlink::server::{Overview, Relay, Shared};
use futures_util::{SinkExt, StreamExt};
use std::time::Duration;
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

type Ws = WebSocketStream<MaybeTlsStream<TcpStream>>;

struct TestServer {
    relay: Shared,
    url: String,
    admin: String,
    _dir: std::path::PathBuf,
}

async fn start_server() -> TestServer {
    start_server_with(|_| {}).await
}

async fn start_server_with(change: impl FnOnce(&mut ServerConfig)) -> TestServer {
    let dir = farlink::util::unique_temp_dir("farlink-e2e");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{addr}");
    // Its own STUN port (tests run side by side).
    let stun_port = std::net::UdpSocket::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let cfg = ServerConfig {
        public_url: url.clone(),
        bind: addr.to_string(),
        data_dir: dir.clone(),
        releases_dir: dir.join("releases"),
        stun_port,
        // Never the internet from tests.
        extra_stun_servers: Vec::new(),
        ..Default::default()
    };
    let mut cfg = cfg;
    change(&mut cfg);
    let (relay, pw) = Relay::new(cfg).unwrap();
    let pw = pw.expect("first start creates a password");
    tokio::spawn(farlink::server::serve(relay.clone(), listener));
    let server = url.clone();
    let admin = blocking(move || farlink::net::Api::login(&server, "", &pw).unwrap()).await;
    TestServer {
        relay,
        url,
        admin,
        _dir: dir,
    }
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(f).await.unwrap()
}

impl TestServer {
    fn ws(&self, path: &str) -> String {
        farlink::util::ws_url(&self.url, path)
    }
    fn api(&self) -> farlink::net::Api {
        farlink::net::Api {
            server: self.url.clone(),
            token: self.admin.clone(),
        }
    }
    async fn overview(&self) -> Overview {
        let api = self.api();
        blocking(move || api.overview().unwrap()).await
    }
}

/// An administrator lets every user (role User) use their computers for 12
/// hours: without it people see no computers (tests about something else).
async fn let_users_in(s: &TestServer) {
    for u in s.overview().await.users.iter().filter(|u| u.role == "user") {
        let (code, answer) = post_json(
            s,
            &format!("/api/users/{}/access", u.id),
            &s.admin,
            serde_json::json!({"hours": 12}),
        )
        .await;
        assert_eq!(code, 200, "{answer}");
    }
}

async fn send(ws: &mut Ws, m: &impl serde::Serialize) {
    ws.send(Message::Text(serde_json::to_string(m).unwrap().into()))
        .await
        .unwrap();
}

/// Next JSON message (skipping pictures), with a timeout.
async fn next_json<T: serde::de::DeserializeOwned>(ws: &mut Ws) -> T {
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(10), ws.next())
            .await
            .expect("timed out")
            .expect("closed")
            .unwrap();
        // Mode notices from the relay are checked separately (next_mode).
        if let Message::Text(t) = msg
            && !t.contains(r#""t":"view_mode""#)
            && !t.contains(r#""t":"direct_"#)
        {
            return serde_json::from_str(&t).unwrap();
        }
    }
}

/// Next "current mode" notice from the relay: (view_only, locked).
async fn next_mode(ws: &mut Ws) -> (bool, bool) {
    loop {
        let msg = tokio::time::timeout(Duration::from_secs(10), ws.next())
            .await
            .expect("timed out")
            .expect("closed")
            .unwrap();
        if let Message::Text(t) = msg
            && let Ok(SessionMsg::ViewMode { view_only, locked }) = serde_json::from_str(&t)
        {
            return (view_only, locked);
        }
    }
}

/// A scripted host that registers like the real helper does.
async fn fake_host(s: &TestServer) -> (Ws, String, String) {
    fake_host_with(s, &s.relay.enroll_token(), "SRV2016").await
}

async fn fake_host_with(s: &TestServer, token: &str, hostname: &str) -> (Ws, String, String) {
    fake_host_installed(s, token, hostname, None).await
}

/// Like `fake_host_with`, coming from the installation `install_id`.
async fn fake_host_installed(
    s: &TestServer,
    token: &str,
    hostname: &str,
    install_id: Option<&str>,
) -> (Ws, String, String) {
    let (mut ws, _) = connect_async(s.ws("/ws/agent")).await.unwrap();
    send(
        &mut ws,
        &AgentMsg::Register {
            enroll_token: Some(token.to_string()),
            machine_id: None,
            secret: None,
            hostname: hostname.into(),
            os: "Windows Server 2016".into(),
            version: farlink::VERSION.into(),
            target: "x86_64-pc-windows-gnu".into(),
            monitors: farlink::desktop::TestPattern::dual().monitors,
            install_id: install_id.map(str::to_string),
        },
    )
    .await;
    let (machine_id, secret) = match next_json::<AgentMsg>(&mut ws).await {
        AgentMsg::Registered {
            machine_id, secret, ..
        } => (machine_id, secret),
        other => panic!("not registered: {other:?}"),
    };
    // Right after: whether to show the "Locate" icon.
    match next_json::<AgentMsg>(&mut ws).await {
        AgentMsg::Locate { on } => assert_eq!(on, s.relay.locate_on()),
        other => panic!("expected locate: {other:?}"),
    }
    // Then the message for everyone (none, or the one that is on).
    match next_json::<AgentMsg>(&mut ws).await {
        AgentMsg::Announce { .. } => {}
        other => panic!("expected the message for everyone: {other:?}"),
    }
    (ws, machine_id, secret)
}

/// Fake host answers an OpenSession by opening its session socket.
async fn accept_session(s: &TestServer, agent: &mut Ws, id: &str, secret: &str) -> (Ws, bool) {
    let AgentMsg::OpenSession {
        session_id,
        view_only,
        ..
    } = next_json::<AgentMsg>(agent).await
    else {
        panic!("expected open_session")
    };
    let url = s.ws(&format!(
        "/ws/host-session/{session_id}?machine={id}&secret={secret}"
    ));
    let (mut host, _) = connect_async(url).await.unwrap();
    send(
        &mut host,
        &SessionMsg::Hello {
            hostname: "SRV2016".into(),
            os: "Windows Server 2016".into(),
            version: "x".into(),
            monitors: farlink::desktop::TestPattern::dual().monitors,
            view_only,
            video: false,
            audio: false,
        },
    )
    .await;
    (host, view_only)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn real_helper_streams_both_monitors_to_admin_viewer() {
    let s = start_server().await;
    let cfg_dir = farlink::util::unique_temp_dir("farlink-e2e-host");
    let cfg = HostConfig {
        server_url: s.url.clone(),
        enroll_token: Some(s.relay.enroll_token()),
        machine_id: None,
        secret: None,
        install_id: None,
    };
    let cfg_path = cfg_dir.join("host.json");
    tokio::spawn(run_agent(
        cfg_path.clone(),
        cfg,
        HostOptions {
            demo: true,
            no_update: true,
        },
    ));

    // The helper enrols and shows up online.
    let mut machine = None;
    for _ in 0..50 {
        let o = s.overview().await;
        if let Some(m) = o.machines.iter().find(|m| m.online) {
            machine = Some(m.clone());
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let machine = machine.expect("host never came online");
    assert_eq!(machine.machine.monitors.len(), 2);
    // It saved its identity and dropped the one-time install token.
    let mut saved: HostConfig = farlink::config::load_json(&cfg_path);
    for _ in 0..50 {
        if saved.is_enrolled() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        saved = farlink::config::load_json(&cfg_path);
    }
    assert!(saved.is_enrolled());
    assert!(saved.enroll_token.is_none());

    // Admin viewer connects and receives the hello plus pictures of both screens.
    let url = s.ws(&format!(
        "/ws/view/{}?token={}&view_only=0",
        machine.machine.id, s.admin
    ));
    let (mut viewer, _) = connect_async(url).await.unwrap();
    let hello: SessionMsg = next_json(&mut viewer).await;
    let SessionMsg::Hello {
        monitors,
        view_only,
        ..
    } = hello
    else {
        panic!("expected hello")
    };
    assert_eq!(monitors.len(), 2);
    assert!(!view_only);
    let mut q = farlink::quality::Quality::preset(farlink::quality::Preset::Fast);
    q.max_fps = 30;
    send(&mut viewer, &SessionMsg::Quality { quality: q }).await;

    let mut seen = std::collections::HashSet::new();
    let mut canvases: std::collections::HashMap<u8, farlink::codec::Canvas> = Default::default();
    while seen.len() < 2 {
        let msg = tokio::time::timeout(Duration::from_secs(20), viewer.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        if let Message::Binary(b) = msg {
            let (h, data) = TileHeader::decode(&b).unwrap();
            canvases
                .entry(h.monitor)
                .or_default()
                .apply(&h, data)
                .unwrap();
            if h.is_last() {
                send(&mut viewer, &SessionMsg::Ack { seq: h.seq }).await;
            }
            seen.insert(h.monitor);
        }
    }
    // Pictures are scaled by the quality setting (Fast is smaller than the screen).
    let f0 = canvases[&0].frame.as_ref().unwrap();
    assert!(q.scale_pct < 100);
    assert_eq!((f0.width, f0.height), q.scaled_size(1600, 900));

    // The viewer asks to draw the pointer itself: shape and position come
    // through the relay as their own small messages.
    send(&mut viewer, &SessionMsg::PointerMode { local: true }).await;
    let (mut shape, mut pos) = (None, None);
    while shape.is_none() || pos.is_none() {
        let msg = tokio::time::timeout(Duration::from_secs(20), viewer.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        match msg {
            Message::Binary(b) => {
                if let Some((h, _)) = TileHeader::decode(&b)
                    && h.is_last()
                {
                    send(&mut viewer, &SessionMsg::Ack { seq: h.seq }).await;
                }
            }
            Message::Text(t) => match serde_json::from_str::<SessionMsg>(&t) {
                Ok(SessionMsg::PointerShape { id, .. }) => shape = Some(id),
                Ok(SessionMsg::Pointer { x, y, shape }) => pos = Some((x, y, shape)),
                _ => {}
            },
            _ => {}
        }
    }
    assert_eq!(
        pos,
        Some((100, 100, shape.unwrap())),
        "the demo pointer's start position"
    );

    // The admin overview lists the live session.
    let o = s.overview().await;
    assert_eq!(o.sessions.len(), 1);
    assert_eq!(o.machines[0].sessions, 1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn view_only_links_block_input_and_can_be_withdrawn() {
    let s = start_server().await;
    let (mut agent, id, secret) = fake_host(&s).await;

    // Admin creates a view-only temporary link.
    let api = s.api();
    let id2 = id.clone();
    let link = blocking(move || api.create_grant(&id2, 60, true, "Support").unwrap()).await;
    let guest = farlink::net::parse_link(&link).expect("link parses");

    let guest_url = s.ws(&format!("/ws/guest/{}", guest.token));
    let guest_task = tokio::spawn(async move { connect_async(guest_url).await.unwrap().0 });
    let (mut host, view_only) = accept_session(&s, &mut agent, &id, &secret).await;
    assert!(view_only, "host is told the session is view-only");
    let mut viewer = guest_task.await.unwrap();
    let SessionMsg::Hello { .. } = next_json::<SessionMsg>(&mut viewer).await else {
        panic!()
    };

    // Mouse/keyboard from a view-only guest never reach the host; acks do.
    send(
        &mut viewer,
        &SessionMsg::Input {
            event: InputEvent::Text {
                text: "format c:".into(),
            },
        },
    )
    .await;
    send(
        &mut viewer,
        &SessionMsg::Input {
            event: InputEvent::Ping {
                mon: 0,
                x: 0.5,
                y: 0.5,
            },
        },
    )
    .await;
    send(&mut viewer, &SessionMsg::Ack { seq: 42 }).await;
    let first: SessionMsg = next_json(&mut host).await;
    assert_eq!(first, SessionMsg::Ack { seq: 42 });

    // Pictures flow from host to guest untouched.
    let tile = farlink::proto::TileHeader {
        monitor: 1,
        format: farlink::proto::TileFormat::Png,
        flags: 1,
        frame_w: 64,
        frame_h: 64,
        x: 0,
        y: 0,
        w: 64,
        h: 64,
        seq: 1,
    }
    .encode(b"png-bytes");
    host.send(Message::Binary(tile.clone().into()))
        .await
        .unwrap();
    loop {
        match tokio::time::timeout(Duration::from_secs(5), viewer.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
        {
            Message::Binary(b) => {
                assert_eq!(b.to_vec(), tile);
                break;
            }
            _ => continue,
        }
    }

    // Withdraw the link: the guest is disconnected with a reason.
    let api = s.api();
    let token = guest.token.clone();
    blocking(move || api.revoke(&token).unwrap()).await;
    let closed: SessionMsg = next_json(&mut viewer).await;
    match closed {
        SessionMsg::Closed { reason } => assert!(reason.contains("withdrew"), "{reason}"),
        other => panic!("expected closed, got {other:?}"),
    }
    // ...and the link no longer opens.
    assert!(
        connect_async(s.ws(&format!("/ws/guest/{}", guest.token)))
            .await
            .is_err()
    );
    let o = s.overview().await;
    assert_eq!(o.grants[0].status, "withdrawn");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn control_links_pass_input_and_expire() {
    let s = start_server().await;
    let (mut agent, id, secret) = fake_host(&s).await;
    let api = s.api();
    let id2 = id.clone();
    let link = blocking(move || api.create_grant(&id2, 30, false, "").unwrap()).await;
    let guest = farlink::net::parse_link(&link).unwrap();

    let guest_url = s.ws(&format!("/ws/guest/{}", guest.token));
    let guest_task = tokio::spawn(async move { connect_async(guest_url).await.unwrap().0 });
    let (mut host, view_only) = accept_session(&s, &mut agent, &id, &secret).await;
    assert!(!view_only);
    let mut viewer = guest_task.await.unwrap();
    let _hello: SessionMsg = next_json(&mut viewer).await;

    let click = SessionMsg::Input {
        event: InputEvent::MouseButton {
            mon: 1,
            x: 0.5,
            y: 0.5,
            button: farlink::proto::MouseButton::Left,
            down: true,
        },
    };
    send(&mut viewer, &click).await;
    assert_eq!(next_json::<SessionMsg>(&mut host).await, click);
    let ping = SessionMsg::Input {
        event: InputEvent::Ping {
            mon: 1,
            x: 0.25,
            y: 0.75,
        },
    };
    send(&mut viewer, &ping).await;
    assert_eq!(
        next_json::<SessionMsg>(&mut host).await,
        ping,
        "pings reach the host"
    );

    // Time passes: the link expires and the session is ended by the server.
    let token = guest.token.clone();
    s.relay
        .with_store(|st| st.grants.get_mut(&token).unwrap().expires = 1);
    assert_eq!(s.relay.expire_sessions(), 1);
    match next_json::<SessionMsg>(&mut viewer).await {
        SessionMsg::Closed { reason } => assert!(reason.contains("expired"), "{reason}"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn offline_machine_and_bad_credentials_are_refused() {
    let s = start_server().await;
    // Wrong admin token.
    assert!(
        connect_async(s.ws("/ws/view/nope?token=bad"))
            .await
            .is_err()
    );
    // Wrong password.
    let url = s.url.clone();
    assert!(
        blocking(move || farlink::net::Api::login(&url, "", "wrong"))
            .await
            .is_err()
    );
    // Bad enrolment token is rejected.
    let (mut ws, _) = connect_async(s.ws("/ws/agent")).await.unwrap();
    send(
        &mut ws,
        &AgentMsg::Register {
            enroll_token: Some("forged".into()),
            machine_id: None,
            secret: None,
            hostname: "x".into(),
            os: "x".into(),
            version: "0".into(),
            target: "t".into(),
            monitors: vec![],
            install_id: None,
        },
    )
    .await;
    assert!(matches!(
        next_json::<AgentMsg>(&mut ws).await,
        AgentMsg::Rejected { .. }
    ));

    // Known but offline machine: viewer gets a clear reason.
    let (agent, id, _) = fake_host(&s).await;
    drop(agent);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let (mut viewer, _) = connect_async(s.ws(&format!("/ws/view/{id}?token={}", s.admin)))
        .await
        .unwrap();
    match next_json::<SessionMsg>(&mut viewer).await {
        SessionMsg::Closed { reason } => assert!(reason.contains("offline"), "{reason}"),
        other => panic!("{other:?}"),
    }
}

/// Two copies of a helper with the same credentials (a second one started by
/// hand): the newer connection takes over and the older one is closed, so it
/// reconnects. It used to stay open but forgotten, and when the newer copy
/// stopped the computer showed as offline although a helper was still running.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_replaced_helper_connection_is_closed() {
    let s = start_server().await;
    let (mut first, id, secret) = fake_host(&s).await;
    let (mut second, _) = connect_async(s.ws("/ws/agent")).await.unwrap();
    send(
        &mut second,
        &AgentMsg::Register {
            enroll_token: None,
            machine_id: Some(id.clone()),
            secret: Some(secret.clone()),
            hostname: "SRV2016".into(),
            os: "Windows Server 2016".into(),
            version: farlink::VERSION.into(),
            target: "x86_64-pc-windows-gnu".into(),
            monitors: farlink::desktop::TestPattern::dual().monitors,
            install_id: None,
        },
    )
    .await;
    assert!(matches!(
        next_json::<AgentMsg>(&mut second).await,
        AgentMsg::Registered { .. }
    ));
    // The first connection ends (a close or end of stream), it is not left hanging.
    let closed = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match first.next().await {
                None | Some(Err(_)) | Some(Ok(Message::Close(_))) => break,
                Some(Ok(_)) => {}
            }
        }
    })
    .await;
    assert!(closed.is_ok(), "the replaced connection stayed open");
    // The newer one is the computer now.
    assert!(
        s.overview()
            .await
            .machines
            .iter()
            .any(|m| m.machine.id == id && m.online)
    );
}

/// The real `farlink-host run`, started twice with the same settings: the
/// second copy stops at once (it would push the first off the relay with the
/// same computer id) and the computer stays online through the first.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_second_helper_on_the_same_computer_stops() {
    let s = start_server().await;
    let dir = std::env::temp_dir().join(format!("farlink-two-hosts-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = dir.join("host.json");
    let helper = |extra: &[&str]| {
        let mut c = std::process::Command::new(env!("CARGO_BIN_EXE_farlink-host"));
        c.args(["run", "--demo", "--no-update"])
            .args(extra)
            .env("FARLINK_HOST_CONFIG", &cfg)
            .env("FARLINK_LOG_STDERR", "1")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::piped());
        c
    };
    let token = s.relay.enroll_token();
    let mut first = helper(&["--server", &s.url, "--token", &token])
        .spawn()
        .unwrap();
    let online = |o: &Overview| o.machines.iter().filter(|m| m.online).count();
    let mut waited = 0;
    while online(&s.overview().await) == 0 {
        assert!(waited < 150, "the first host never came online");
        tokio::time::sleep(Duration::from_millis(100)).await;
        waited += 1;
    }
    // Online on the relay a moment before the host has saved who it is now.
    let enrolled = |text: &str| {
        serde_json::from_str::<serde_json::Value>(text)
            .is_ok_and(|v| v["machine_id"].is_string() && v["enroll_token"].is_null())
    };
    let mut waited = 0;
    let saved = loop {
        let text = std::fs::read_to_string(&cfg).unwrap_or_default();
        if enrolled(&text) {
            break text;
        }
        assert!(
            waited < 150,
            "the first host never saved its computer id: {text}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        waited += 1;
    };

    // The second copy, even with an install token, stops without touching the settings.
    let mut second = helper(&["--server", &s.url, "--token", &token])
        .spawn()
        .unwrap();
    let mut waited = 0;
    while second.try_wait().unwrap().is_none() {
        if waited == 100 {
            let _ = second.kill();
            let _ = first.kill();
            panic!("the second host kept running");
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        waited += 1;
    }
    let out = second.wait_with_output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(err.contains("already running"), "{err}");
    assert!(
        err.contains(&format!("process {}", first.id())),
        "names the running one: {err}"
    );
    assert_eq!(
        std::fs::read_to_string(&cfg).unwrap(),
        saved,
        "settings left alone"
    );

    // Still one computer, still online through the first helper.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let o = s.overview().await;
    assert_eq!(o.machines.len(), 1);
    assert_eq!(online(&o), 1);
    assert!(
        first.try_wait().unwrap().is_none(),
        "the first host keeps running"
    );

    // Once it is gone, a new copy may run.
    first.kill().unwrap();
    first.wait().unwrap();
    let mut third = helper(&[]).spawn().unwrap();
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(
        third.try_wait().unwrap().is_none(),
        "the lock was left behind by a killed host"
    );
    third.kill().unwrap();
    third.wait().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn published_updates_are_offered_and_verified() {
    let s = start_server().await;
    let target = "x86_64-pc-windows-gnu";
    let rel = s.relay.cfg.releases_dir.join(target);
    std::fs::create_dir_all(&rel).unwrap();
    std::fs::write(rel.join("farlink-host.exe"), b"new host build").unwrap();
    std::fs::write(s.relay.cfg.releases_dir.join("version.txt"), "9.1.0\n").unwrap();

    let url = s.url.clone();
    let (info, older, same) = blocking(move || {
        let older = farlink::update::check(&url, "farlink-host", target, "0.1.0").unwrap();
        let same = farlink::update::check(&url, "farlink-host", target, "9.1.0").unwrap();
        let info = older.clone().unwrap();
        let bytes = farlink::update::download(&url, &info).unwrap();
        assert_eq!(bytes, b"new host build");
        (info, older, same)
    })
    .await;
    assert!(older.is_some());
    assert!(same.is_none(), "no update when already current");
    assert_eq!(info.version, "9.1.0");
    assert_eq!(
        info.path,
        "/download/x86_64-pc-windows-gnu/farlink-host.exe"
    );

    // Connected hosts with an older version are told to update.
    let (mut agent, _, _) = fake_host(&s).await;
    match next_json::<AgentMsg>(&mut agent).await {
        AgentMsg::UpdateAvailable { version, force } => {
            assert_eq!(version, "9.1.0");
            assert!(!force, "a normal offer");
        }
        other => panic!("{other:?}"),
    }
}

/// Updates restart the host: an older host is told only once nobody has been
/// connected to its computer for `update_quiet_secs`, and only once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn hosts_are_offered_updates_only_when_nobody_uses_them() {
    let s = start_server_with(|c| c.update_quiet_secs = 2).await;
    let (mut agent, id, secret) = fake_host(&s).await;
    assert_eq!(
        s.relay.quiet_for(Some(&id)),
        Some(Duration::MAX),
        "never used"
    );
    let url = s.ws(&format!("/ws/view/{id}?token={}", s.admin));
    let viewer_task = tokio::spawn(async move { connect_async(url).await.unwrap().0 });
    let (_host, _) = accept_session(&s, &mut agent, &id, &secret).await;
    let mut viewer = viewer_task.await.unwrap();
    let _hello: SessionMsg = next_json(&mut viewer).await;

    std::fs::create_dir_all(&s.relay.cfg.releases_dir).unwrap();
    std::fs::write(s.relay.cfg.releases_dir.join("version.txt"), "99.0.0\n").unwrap();
    assert_eq!(s.relay.quiet_for(Some(&id)), None, "someone is connected");
    assert_eq!(s.relay.quiet_for(None), None);
    assert_eq!(s.relay.offer_updates(), 0, "not while someone is connected");
    assert!(
        tokio::time::timeout(Duration::from_millis(300), agent.next())
            .await
            .is_err(),
        "nothing sent to the host"
    );

    viewer.close(None).await.unwrap();
    let left = std::time::Instant::now();
    while s.relay.quiet_for(Some(&id)).is_none() {
        assert!(
            left.elapsed() < Duration::from_secs(10),
            "session never ended"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(s.relay.offer_updates(), 0, "not right after either");
    assert!(!s.relay.quiet_enough(None), "the server waits too");
    tokio::time::sleep(Duration::from_millis(2100)).await;
    assert!(s.relay.quiet_enough(None));
    s.relay.offer_updates();
    match next_json::<AgentMsg>(&mut agent).await {
        AgentMsg::UpdateAvailable { version, force } => {
            assert_eq!(version, "99.0.0");
            assert!(!force);
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(s.relay.offer_updates(), 0, "told once");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_desktop_app_package_is_offered_to_linux_apps_only() {
    let s = start_server().await;
    let linux = "aarch64-unknown-linux-gnu";
    let rel = s.relay.cfg.releases_dir.join(linux);
    std::fs::create_dir_all(&rel).unwrap();
    std::fs::write(rel.join("farlink"), b"bare app").unwrap();
    std::fs::write(rel.join("farlink.deb"), b"app package").unwrap();
    std::fs::write(s.relay.cfg.releases_dir.join("version.txt"), "9.2.0\n").unwrap();

    let url = s.url.clone();
    blocking(move || {
        let deb = farlink::util::DEB_APP;
        let info = farlink::update::check(&url, deb, linux, "0.1.0")
            .unwrap()
            .expect("package offered");
        assert_eq!(info.path, "/download/aarch64-unknown-linux-gnu/farlink.deb");
        assert_eq!(
            farlink::update::download(&url, &info).unwrap(),
            b"app package"
        );
        // The bare program is still there for apps not installed from the package.
        let bare = farlink::update::check(&url, "farlink", linux, "0.1.0")
            .unwrap()
            .unwrap();
        assert_eq!(farlink::update::download(&url, &bare).unwrap(), b"bare app");
        // No package for Windows, and no other file names through the download route.
        assert!(
            farlink::update::check(&url, deb, "x86_64-pc-windows-gnu", "0.1.0")
                .unwrap()
                .is_none()
        );
        assert!(
            ureq::get(&format!("{url}/download/{linux}/farlink.deb.part"))
                .call()
                .is_err()
        );
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn admin_forces_helper_updates_and_sees_how_they_went() {
    let s = start_server().await;
    let (mut agent, id, secret) = fake_host(&s).await;
    let overview = |s: &TestServer| {
        let api = farlink::net::Api {
            server: s.url.clone(),
            token: s.admin.clone(),
        };
        blocking(move || api.overview().unwrap())
    };
    let machine = |o: &farlink::server::Overview| {
        o.machines
            .iter()
            .find(|m| m.machine.id == id)
            .unwrap()
            .clone()
    };
    let post = |s: &TestServer, path: &str, token: &str| {
        let (url, token) = (format!("{}{path}", s.url), token.to_string());
        blocking(move || {
            match ureq::post(&url)
                .header("Authorization", format!("Bearer {token}"))
                .send_empty()
            {
                Ok(mut r) => (200, r.body_mut().read_json::<serde_json::Value>().unwrap()),
                Err(ureq::Error::StatusCode(c)) => (c, serde_json::Value::Null),
                Err(e) => panic!("{e}"),
            }
        })
    };
    let update_path = format!("/api/machines/{id}/update");
    let admin = farlink::net::Api {
        server: s.url.clone(),
        token: s.admin.clone(),
    };

    // Nothing published yet: the server explains why.
    let a = admin.clone();
    let id2 = id.clone();
    let err = blocking(move || a.update_machine(&id2).unwrap_err().to_string()).await;
    assert!(err.contains("No version is published"), "{err}");

    // The helper reports its version; a newer one gets published.
    for _ in 0..50 {
        if s.relay.is_online(&id) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let m = machine(&overview(&s).await);
    assert!(m.online);
    assert_eq!(m.machine.version, farlink::VERSION);
    assert!(m.up_to_date && !m.updating && m.update_error.is_none());
    std::fs::create_dir_all(&s.relay.cfg.releases_dir).unwrap();
    std::fs::write(s.relay.cfg.releases_dir.join("version.txt"), "99.0.0\n").unwrap();
    let m = machine(&overview(&s).await);
    assert!(!m.up_to_date, "older than the published version");

    // Only the administrator may force updates.
    assert_eq!(post(&s, &update_path, "not-a-session").await.0, 401);
    assert_eq!(
        post(&s, "/api/machines/update-all", "not-a-session")
            .await
            .0,
        401
    );

    // "Update": the helper is told to install it even if it would not on its own.
    let (code, v) = post(&s, &update_path, &s.admin).await;
    assert_eq!(code, 200);
    assert_eq!(v["version"], "99.0.0");
    match next_json::<AgentMsg>(&mut agent).await {
        AgentMsg::UpdateAvailable { version, force } => assert!(force && version == "99.0.0"),
        other => panic!("{other:?}"),
    }
    assert!(machine(&overview(&s).await).updating, "shown as updating");
    // Already being updated: "Update all" leaves it out.
    assert_eq!(
        post(&s, "/api/machines/update-all", &s.admin).await.1["updating"],
        0
    );

    // The helper could not install it: the administrator sees why.
    send(
        &mut agent,
        &AgentMsg::UpdateFailed {
            version: "99.0.0".into(),
            error: "checksum mismatch".into(),
            log: String::new(),
        },
    )
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let m = machine(&overview(&s).await);
    assert!(!m.updating);
    assert_eq!(m.update_error.as_deref(), Some("checksum mismatch"));
    // "Update all" tries it again.
    assert_eq!(
        post(&s, "/api/machines/update-all", &s.admin).await.1["updating"],
        1
    );
    assert!(matches!(
        next_json::<AgentMsg>(&mut agent).await,
        AgentMsg::UpdateAvailable { force: true, .. }
    ));

    // Next try works: the helper comes back with the new version, the error is gone.
    drop(agent);
    let (mut ws, _) = connect_async(s.ws("/ws/agent")).await.unwrap();
    send(
        &mut ws,
        &AgentMsg::Register {
            enroll_token: None,
            machine_id: Some(id.clone()),
            secret: Some(secret),
            hostname: "SRV2016".into(),
            os: "Windows Server 2016".into(),
            version: "99.0.0".into(),
            target: "x86_64-pc-windows-gnu".into(),
            monitors: vec![],
            install_id: None,
        },
    )
    .await;
    assert!(matches!(
        next_json::<AgentMsg>(&mut ws).await,
        AgentMsg::Registered { .. }
    ));
    let m = machine(&overview(&s).await);
    assert_eq!(m.machine.version, "99.0.0");
    assert!(m.up_to_date && !m.updating && m.update_error.is_none());

    // Up to date: nothing to do.
    assert_eq!(post(&s, &update_path, &s.admin).await.0, 400);
    assert_eq!(
        post(&s, "/api/machines/update-all", &s.admin).await.1["updating"],
        0
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn install_link_serves_ready_made_scripts() {
    let s = start_server().await;
    let token = s.relay.enroll_token();
    let base = s.url.clone();
    let (page, sh, ps, bad) = blocking(move || {
        let get = |p: &str| {
            ureq::get(&format!("{base}{p}"))
                .call()
                .map(|mut r| r.body_mut().read_to_string().unwrap())
        };
        (
            get(&format!("/install/{token}")).unwrap(),
            get(&format!("/install/{token}/linux.sh")).unwrap(),
            get(&format!("/install/{token}/windows.ps1")).unwrap(),
            get("/install/not-the-token/linux.sh").is_err(),
        )
    })
    .await;
    let base = s.url.clone();
    let (admin, js, css, expired) = blocking(move || {
        let get = |p: &str| {
            ureq::get(&format!("{base}{p}"))
                .call()
                .unwrap()
                .body_mut()
                .read_to_string()
                .unwrap()
        };
        (
            get("/"),
            get("/assets/viewer.js"),
            get("/assets/app.css"),
            get("/g/0000"),
        )
    })
    .await;
    assert!(admin.contains("Sign in") && admin.contains("Temporary links"));
    assert!(js.contains("new WebSocket"));
    assert!(css.contains("--accent"));
    assert!(expired.contains("expired or the access was withdrawn"));
    assert!(page.contains("10 / 11 / Server 2016+"));
    assert!(sh.contains(&format!("SERVER='{}'", s.url)));
    assert!(ps.contains("farlink-host.exe"));
    assert!(bad, "wrong install token gives an error");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn install_pages_have_host_and_client_sections_and_pages_of_their_own() {
    let s = start_server().await;
    let token = s.relay.enroll_token();
    // A person's own link, for the pages below.
    let (_, created) = post_json(
        &s,
        "/api/users",
        &s.admin,
        serde_json::json!({"name": "Bea", "login": "bea", "password": "bea-pass-1"}),
    )
    .await;
    let bea_token = created["install_url"]
        .as_str()
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_string();
    let base = s.url.clone();
    let pages = blocking(move || {
        let get = |p: String| match ureq::get(&format!("{base}{p}")).call() {
            Ok(mut r) => (200, r.body_mut().read_to_string().unwrap()),
            Err(ureq::Error::StatusCode(code)) => (code, String::new()),
            Err(e) => panic!("{p}: {e}"),
        };
        [
            format!("/install/{token}"),
            format!("/install/{token}/host"),
            format!("/install/{token}/host/windows"),
            format!("/install/{token}/host/linux"),
            "/app".to_string(),
            "/app/windows".to_string(),
            "/app/linux".to_string(),
            format!("/install/{token}/host/macos"),
            "/app/macos".to_string(),
            "/install/not-the-token/host".to_string(),
            "/install/not-the-token/host/windows".to_string(),
            format!("/install/{bea_token}/host/linux"),
        ]
        .map(get)
    })
    .await;
    let [
        all,
        host,
        host_win,
        host_lin,
        app,
        app_win,
        app_lin,
        mac,
        app_mac,
        bad,
        bad_os,
        bea,
    ] = pages;
    let version = s
        .relay
        .release_version()
        .unwrap_or_else(|| farlink::VERSION.into());
    for (code, page) in [&all, &host, &host_win, &host_lin, &app, &app_win, &app_lin] {
        assert_eq!(*code, 200);
        assert!(page.contains(&format!("v{version}")), "version in the hero");
        assert!(!page.contains("{{"));
    }
    assert!(
        all.1.contains("I want to give access to my PC")
            && all.1.contains("I want to connect to remote PCs")
    );
    assert!(
        host.1.contains("I want to give access to my PC") && !host.1.contains("I want to connect")
    );
    assert!(app.1.contains("I want to connect to remote PCs") && !app.1.contains("give access"));
    assert!(host_win.1.contains(&format!(
        "/install/{}/install-windows.cmd",
        s.relay.enroll_token()
    )));
    assert!(!host_win.1.contains("linux.sh"));
    assert!(host_lin.1.contains(&format!(
        "{}/install/{}/linux.sh",
        s.url,
        s.relay.enroll_token()
    )));
    assert!(app_win.1.contains("farlink.exe") && !app_win.1.contains("farlink.deb"));
    assert!(app_lin.1.contains("farlink.deb") && !app_lin.1.contains("farlink.exe"));
    assert_eq!(mac.0, 404, "no such system");
    assert_eq!(app_mac.0, 404);
    assert_eq!(bad.0, 404, "wrong install token");
    assert_eq!(bad_os.0, 404);
    assert_eq!(bea.0, 200);
    assert!(
        bea.1.contains("This link was made for") && bea.1.contains("<b>Bea</b>"),
        "a person's link always gets their page"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_person_sees_and_controls_only_their_own_computer() {
    let s = start_server().await;
    // Admin adds Anna and gets her personal install link.
    let (base, admin) = (s.url.clone(), s.admin.clone());
    let created: serde_json::Value = blocking(move || {
        ureq::post(&format!("{base}/api/users"))
            .header("Authorization", &format!("Bearer {admin}"))
            .send_json(
                serde_json::json!({"name": "Anna", "login": "anna", "password": "anna-pass-1"}),
            )
            .unwrap()
            .body_mut()
            .read_json()
            .unwrap()
    })
    .await;
    let_users_in(&s).await;
    let install_url = created["install_url"].as_str().unwrap().to_string();
    let anna_token = install_url.rsplit('/').next().unwrap().to_string();

    // Her install link opens the install page.
    let page = blocking(move || {
        ureq::get(&install_url)
            .call()
            .unwrap()
            .body_mut()
            .read_to_string()
            .unwrap()
    })
    .await;
    assert!(
        page.contains(&format!("/install/{anna_token}/install-windows.cmd")),
        "install page for her link"
    );

    // One computer installed with her link, one with the general link.
    let (mut anna_agent, anna_pc, anna_secret) = fake_host_with(&s, &anna_token, "ANNA-PC").await;
    let (_office_agent, office_pc, _) = fake_host_with(&s, &s.relay.enroll_token(), "OFFICE").await;
    // Her computer has a UPS: the administrator sees it, she won't.
    send(
        &mut anna_agent,
        &AgentMsg::Ups {
            units: vec![farlink::ups::demo_ups()],
        },
    )
    .await;
    wait_overview(&s, |o| {
        o.machines
            .iter()
            .any(|m| m.machine.id == anna_pc && m.ups.is_some())
    })
    .await;

    // The admin sees both, and that Anna's is installed and hers.
    let o = s.overview().await;
    assert_eq!(o.machines.len(), 2);
    let anna_view = o.users.iter().find(|u| u.login == "anna").unwrap();
    assert_eq!(anna_view.machines, vec![anna_pc.clone()]);
    assert_eq!(
        o.machines
            .iter()
            .find(|m| m.machine.id == anna_pc)
            .unwrap()
            .user_names,
        ["Anna"]
    );

    // Anna signs in: only her computer, nothing else.
    let url = s.url.clone();
    let anna =
        blocking(move || farlink::net::Api::login(&url, "anna", "anna-pass-1").unwrap()).await;
    let api = farlink::net::Api {
        server: s.url.clone(),
        token: anna.clone(),
    };
    let mine = blocking(move || api.overview().unwrap()).await;
    assert_eq!(mine.role, "user");
    assert_eq!(mine.user_name, "Anna");
    assert_eq!(mine.machines.len(), 1);
    assert_eq!(mine.machines[0].machine.id, anna_pc);
    assert!(mine.users.is_empty() && mine.grants.is_empty() && mine.install_url.is_empty());
    // She is not a technical person: no technical details at all.
    let pc = &mine.machines[0];
    assert!(
        pc.machine.hostname.is_empty()
            && pc.machine.version.is_empty()
            && pc.machine.users.is_empty()
    );
    assert!(
        pc.stats.is_none()
            && pc.load.is_empty()
            && pc.disk_health.is_none()
            && pc.ups.is_none()
            && pc.activity.is_none()
    );
    assert!(pc.user_names.is_empty() && pc.up_to_date && pc.update_error.is_none());

    // She cannot open the office computer or use admin functions.
    assert!(
        connect_async(s.ws(&format!("/ws/view/{office_pc}?token={anna}")))
            .await
            .is_err()
    );
    let api = farlink::net::Api {
        server: s.url.clone(),
        token: anna.clone(),
    };
    let office = office_pc.clone();
    assert!(
        blocking(move || api.create_grant(&office, 30, true, ""))
            .await
            .is_err()
    );

    // She controls her own computer.
    let url = s.ws(&format!("/ws/view/{anna_pc}?token={anna}"));
    let viewer_task = tokio::spawn(async move { connect_async(url).await.unwrap().0 });
    let (mut host, view_only) = accept_session(&s, &mut anna_agent, &anna_pc, &anna_secret).await;
    assert!(!view_only);
    let mut viewer = viewer_task.await.unwrap();
    let _hello: SessionMsg = next_json(&mut viewer).await;
    let key = SessionMsg::Input {
        event: InputEvent::Key {
            key: "Enter".into(),
            down: true,
        },
    };
    send(&mut viewer, &key).await;
    assert_eq!(next_json::<SessionMsg>(&mut host).await, key);
    assert_eq!(s.overview().await.sessions[0]["who"], "Anna");
    let api = farlink::net::Api {
        server: s.url.clone(),
        token: anna.clone(),
    };
    let mine = blocking(move || api.overview().unwrap()).await;
    assert!(
        mine.sessions.is_empty(),
        "who is connected is not hers to see"
    );
    assert_eq!(mine.machines[0].sessions, 1, "but that it is in use is");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn files_go_both_ways_in_control_sessions_only() {
    use farlink::proto::FileChunk;
    let s = start_server().await;
    let cfg_dir = farlink::util::unique_temp_dir("farlink-e2e-files");
    let cfg = HostConfig {
        server_url: s.url.clone(),
        enroll_token: Some(s.relay.enroll_token()),
        machine_id: None,
        secret: None,
        install_id: None,
    };
    tokio::spawn(run_agent(
        cfg_dir.join("host.json"),
        cfg,
        HostOptions {
            demo: true,
            no_update: true,
        },
    ));
    let mut id = None;
    for _ in 0..50 {
        if let Some(m) = s.overview().await.machines.iter().find(|m| m.online) {
            id = Some(m.machine.id.clone());
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let id = id.expect("online");
    let remote_dir = cfg_dir.join("remote");
    std::fs::create_dir_all(&remote_dir).unwrap();

    let (mut viewer, _) = connect_async(s.ws(&format!("/ws/view/{id}?token={}", s.admin)))
        .await
        .unwrap();
    let _hello: SessionMsg = next_json(&mut viewer).await;
    send(&mut viewer, &SessionMsg::Watch { monitors: vec![] }).await; // no pictures needed

    // Upload a file in two pieces.
    let data: Vec<u8> = (0..300_000u32).map(|i| (i * 7 % 256) as u8).collect();
    let up = SessionMsg::FsUpload {
        req: 1,
        dir: remote_dir.display().to_string(),
        name: "report.bin".into(),
        size: data.len() as u64,
    };
    send(&mut viewer, &up).await;
    let (a, b) = data.split_at(200_000);
    viewer
        .send(Message::Binary(
            FileChunk {
                req: 1,
                last: false,
            }
            .encode(a)
            .into(),
        ))
        .await
        .unwrap();
    viewer
        .send(Message::Binary(
            FileChunk { req: 1, last: true }.encode(b).into(),
        ))
        .await
        .unwrap();
    let done = loop {
        if let SessionMsg::FsDone {
            req: 1,
            path,
            error,
        } = next_json::<SessionMsg>(&mut viewer).await
        {
            break (path, error);
        }
    };
    assert!(done.1.is_none(), "{:?}", done.1);
    assert_eq!(std::fs::read(remote_dir.join("report.bin")).unwrap(), data);

    // A bigger upload: the helper says how much it has written as it goes
    // (what the viewer sent can be far ahead of that), then that it's done.
    let big: Vec<u8> = (0..FileChunk::SIZE as u32 * 10)
        .map(|i| (i % 249) as u8)
        .collect();
    let up = SessionMsg::FsUpload {
        req: 4,
        dir: remote_dir.display().to_string(),
        name: "big.bin".into(),
        size: big.len() as u64,
    };
    send(&mut viewer, &up).await;
    let pieces: Vec<&[u8]> = big.chunks(FileChunk::SIZE).collect();
    for (i, p) in pieces.iter().enumerate() {
        viewer
            .send(Message::Binary(
                FileChunk {
                    req: 4,
                    last: i + 1 == pieces.len(),
                }
                .encode(p)
                .into(),
            ))
            .await
            .unwrap();
    }
    let mut reports = Vec::new();
    loop {
        match next_json::<SessionMsg>(&mut viewer).await {
            SessionMsg::FsProgress { req: 4, done } => reports.push(done),
            SessionMsg::FsDone { req: 4, error, .. } => {
                assert!(error.is_none(), "{error:?}");
                break;
            }
            _ => {}
        }
    }
    assert_eq!(
        reports,
        [FileChunk::PROGRESS_EVERY, 2 * FileChunk::PROGRESS_EVERY]
    );
    assert_eq!(std::fs::read(remote_dir.join("big.bin")).unwrap(), big);
    std::fs::remove_file(remote_dir.join("big.bin")).unwrap();

    // List the folder and download the file back.
    send(
        &mut viewer,
        &SessionMsg::FsList {
            req: 2,
            path: remote_dir.display().to_string(),
        },
    )
    .await;
    loop {
        if let SessionMsg::FsListing { entries, .. } = next_json::<SessionMsg>(&mut viewer).await {
            assert_eq!(entries.len(), 1);
            assert_eq!(entries[0].size, 300_000);
            break;
        }
    }
    send(
        &mut viewer,
        &SessionMsg::FsDownload {
            req: 3,
            path: done.0.clone(),
        },
    )
    .await;
    let mut got = Vec::new();
    loop {
        match tokio::time::timeout(Duration::from_secs(10), viewer.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
        {
            Message::Binary(b) => {
                if let Some((c, d)) = FileChunk::decode(&b) {
                    assert_eq!(c.req, 3);
                    got.extend_from_slice(d);
                    if c.last {
                        break;
                    }
                }
            }
            _ => continue,
        }
    }
    assert_eq!(got, data);

    // A view-only session gets no file access at all.
    let (mut watcher, _) =
        connect_async(s.ws(&format!("/ws/view/{id}?token={}&view_only=1", s.admin)))
            .await
            .unwrap();
    let _hello: SessionMsg = next_json(&mut watcher).await;
    send(&mut watcher, &SessionMsg::Watch { monitors: vec![] }).await;
    send(
        &mut watcher,
        &SessionMsg::FsList {
            req: 9,
            path: remote_dir.display().to_string(),
        },
    )
    .await;
    let answer = tokio::time::timeout(Duration::from_millis(1500), async {
        loop {
            if let Some(Ok(Message::Text(t))) = watcher.next().await
                && t.contains("fs_listing")
            {
                return;
            }
        }
    })
    .await;
    assert!(answer.is_err(), "view-only session must not list files");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_the_admin_renames_and_everyone_sees_the_new_name() {
    let s = start_server().await;
    let (base, admin) = (s.url.clone(), s.admin.clone());
    let created: serde_json::Value = blocking(move || {
        ureq::post(&format!("{base}/api/users"))
            .header("Authorization", &format!("Bearer {admin}"))
            .send_json(
                serde_json::json!({"name": "Anna", "login": "anna", "password": "anna-pass-1"}),
            )
            .unwrap()
            .body_mut()
            .read_json()
            .unwrap()
    })
    .await;
    let_users_in(&s).await;
    let anna_token = created["install_url"]
        .as_str()
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_string();
    let (_agent, pc, _) = fake_host_with(&s, &anna_token, "ANNA-PC").await;

    // The admin renames it.
    let api = s.api();
    let id = pc.clone();
    blocking(move || api.rename(&id, "  Anna's laptop  ").unwrap()).await;
    assert_eq!(s.overview().await.machines[0].machine.name, "Anna's laptop");

    // Anna sees the new name, but may not rename it herself.
    let url = s.url.clone();
    let anna =
        blocking(move || farlink::net::Api::login(&url, "anna", "anna-pass-1").unwrap()).await;
    let api = farlink::net::Api {
        server: s.url.clone(),
        token: anna,
    };
    let id = pc.clone();
    let (mine, refused) = blocking(move || {
        (
            api.overview().unwrap(),
            api.rename(&id, "Mine now").is_err(),
        )
    })
    .await;
    assert_eq!(mine.machines[0].machine.name, "Anna's laptop");
    assert!(refused, "only the administrator renames computers");

    // Empty names are refused; a temporary link shows the new name.
    let api = s.api();
    let id = pc.clone();
    let (empty_refused, link) = blocking(move || {
        (
            api.rename(&id, "   ").is_err(),
            api.create_grant(&id, 30, true, "").unwrap(),
        )
    })
    .await;
    assert!(empty_refused);
    let token = farlink::net::parse_link(&link).unwrap().token;
    let base = s.url.clone();
    let info: serde_json::Value = blocking(move || {
        ureq::get(&format!("{base}/api/guest/{token}"))
            .call()
            .unwrap()
            .body_mut()
            .read_json()
            .unwrap()
    })
    .await;
    assert_eq!(info["name"], "Anna's laptop");
    assert_eq!(s.overview().await.machines[0].machine.name, "Anna's laptop");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn tags_are_the_admins_and_follow_the_computers() {
    let s = start_server().await;
    let (base, admin) = (s.url.clone(), s.admin.clone());
    let created: serde_json::Value = blocking(move || {
        ureq::post(&format!("{base}/api/users"))
            .header("Authorization", &format!("Bearer {admin}"))
            .send_json(
                serde_json::json!({"name": "Anna", "login": "anna", "password": "anna-pass-1"}),
            )
            .unwrap()
            .body_mut()
            .read_json()
            .unwrap()
    })
    .await;
    let_users_in(&s).await;
    let anna_token = created["install_url"]
        .as_str()
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_string();
    let (_agent, pc, _) = fake_host_with(&s, &anna_token, "ANNA-PC").await;

    // The administrator makes tags and puts two on the computer.
    let api = s.api();
    let id = pc.clone();
    let (wol, office, dup, bad_color) = blocking(move || {
        let wol = api.create_tag("WoL", "teal").unwrap();
        let office = api.create_tag("Office", "blue").unwrap();
        api.set_machine_tags(&id, &[wol.id.clone(), office.id.clone()])
            .unwrap();
        (
            wol,
            office,
            api.create_tag("wol", "red").is_err(),
            api.create_tag("x", "beige").is_err(),
        )
    })
    .await;
    assert!(dup && bad_color, "unique names, palette colours only");
    let o = s.overview().await;
    assert_eq!(
        o.tags.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
        ["Office", "WoL"],
        "sorted by name"
    );
    assert_eq!(
        o.machines[0].machine.tags,
        [wol.id.clone(), office.id.clone()]
    );

    // Anna sees her computer, but neither the tags nor any way to change them.
    let url = s.url.clone();
    let anna =
        blocking(move || farlink::net::Api::login(&url, "anna", "anna-pass-1").unwrap()).await;
    let api = farlink::net::Api {
        server: s.url.clone(),
        token: anna,
    };
    let (id, tag) = (pc.clone(), wol.id.clone());
    let (mine, refused) = blocking(move || {
        let refused = [
            api.create_tag("Mine", "red").is_err(),
            api.edit_tag(&tag, "Mine", "red").is_err(),
            api.delete_tag(&tag).is_err(),
            api.set_machine_tags(&id, &[]).is_err(),
        ];
        (api.overview().unwrap(), refused)
    })
    .await;
    assert_eq!(mine.machines.len(), 1);
    assert!(
        mine.machines[0].machine.tags.is_empty() && mine.tags.is_empty(),
        "tags are the administrator's"
    );
    assert_eq!(refused, [true; 4], "only the administrator changes tags");

    // Renamed and recoloured; removing a tag takes it off the computer; it survives a restart of the relay's state.
    let api = s.api();
    let (w, o_id, id) = (wol.id.clone(), office.id.clone(), pc.clone());
    let unknown = blocking(move || {
        api.edit_tag(&w, "Wake-on-LAN", "green").unwrap();
        api.delete_tag(&o_id).unwrap();
        api.set_machine_tags(&id, &["nope".into()]).is_err()
    })
    .await;
    assert!(unknown, "only existing tags");
    let o = s.overview().await;
    assert_eq!(o.tags.len(), 1);
    assert_eq!(
        (o.tags[0].name.as_str(), o.tags[0].color.as_str()),
        ("Wake-on-LAN", "green")
    );
    assert_eq!(o.machines[0].machine.tags, [wol.id.clone()]);
    let saved = std::fs::read_to_string(s._dir.join("state.json")).unwrap();
    let store: farlink::grants::Store = serde_json::from_str(&saved).unwrap();
    assert_eq!(store.machines[&pc].tags, [wol.id]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn notes_are_the_admins_and_heartbeats_bring_load_and_disks() {
    let s = start_server().await;
    let (base, admin) = (s.url.clone(), s.admin.clone());
    let created: serde_json::Value = blocking(move || {
        ureq::post(&format!("{base}/api/users"))
            .header("Authorization", &format!("Bearer {admin}"))
            .send_json(
                serde_json::json!({"name": "Anna", "login": "anna", "password": "anna-pass-1"}),
            )
            .unwrap()
            .body_mut()
            .read_json()
            .unwrap()
    })
    .await;
    let_users_in(&s).await;
    let anna_token = created["install_url"]
        .as_str()
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_string();
    let (mut agent, pc, _) = fake_host_with(&s, &anna_token, "ANNA-PC").await;
    assert_eq!(
        s.overview().await.machines[0].stats,
        None,
        "no stats before the first heartbeat"
    );

    // The admin writes notes; they come back in the overview (the web admin reads the same).
    let api = s.api();
    let id = pc.clone();
    blocking(move || api.set_notes(&id, "Kitchen\r\nprinter on USB\n\n").unwrap()).await;
    assert_eq!(
        s.overview().await.machines[0].machine.notes,
        "Kitchen\nprinter on USB"
    );

    // Anna sees her computer but not the notes, and may not write them.
    let url = s.url.clone();
    let anna =
        blocking(move || farlink::net::Api::login(&url, "anna", "anna-pass-1").unwrap()).await;
    let api = farlink::net::Api {
        server: s.url.clone(),
        token: anna,
    };
    let id = pc.clone();
    let (mine, refused) =
        blocking(move || (api.overview().unwrap(), api.set_notes(&id, "mine").is_err())).await;
    assert_eq!(mine.machines[0].machine.notes, "");
    assert!(refused, "only the administrator writes notes");
    let api = s.api();
    let id = pc.clone();
    let too_long = "x".repeat(farlink::grants::MAX_NOTES + 1);
    assert!(blocking(move || api.set_notes(&id, &too_long).is_err()).await);

    // A heartbeat with stats shows up for both of them.
    let stats = farlink::sysstat::demo_stats();
    send(
        &mut agent,
        &AgentMsg::Heartbeat {
            monitors: farlink::desktop::TestPattern::dual().monitors,
            stats: Some(stats.clone()),
        },
    )
    .await;
    let mut seen = None;
    for _ in 0..50 {
        seen = s.overview().await.machines[0].stats.clone();
        if seen.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(seen, Some(stats.clone()));
    // A user given it sees none of it: users are not technical people.
    let api = farlink::net::Api {
        server: s.url.clone(),
        token: mine_token(&s).await,
    };
    let users_view = blocking(move || api.overview().unwrap()).await;
    assert_eq!(users_view.machines.len(), 1);
    assert!(users_view.machines[0].stats.is_none() && users_view.machines[0].load.is_empty());
    let theirs = s.overview().await;
    assert_eq!(theirs.machines[0].stats, Some(stats.clone()));
    // ... including the network interfaces and their addresses.
    assert!(!stats.ifaces.is_empty());
    assert_eq!(
        theirs.machines[0].stats.as_ref().unwrap().ifaces,
        stats.ifaces
    );
    // ... with the CPU / memory history for the chart.
    let load = &theirs.machines[0].load;
    assert_eq!(load.len(), 1);
    assert_eq!(load[0].cpu, 12.5);
    assert!((load[0].mem - 37.5).abs() < 0.01);
    assert_eq!(
        load[0].net, stats.net,
        "network traffic for the second chart"
    );
    assert!(load[0].net.is_some());

    // Offline: no load shown any more, notes stay.
    drop(agent);
    let mut gone = false;
    for _ in 0..100 {
        let m = s.overview().await.machines[0].clone();
        if !m.online {
            assert_eq!(m.stats, None);
            assert!(m.load.is_empty());
            assert_eq!(m.machine.notes, "Kitchen\nprinter on USB");
            gone = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(gone);
}

async fn mine_token(s: &TestServer) -> String {
    let url = s.url.clone();
    blocking(move || farlink::net::Api::login(&url, "anna", "anna-pass-1").unwrap()).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn view_only_can_be_switched_during_a_session_unless_the_link_forbids_it() {
    let s = start_server().await;
    let (mut agent, id, secret) = fake_host(&s).await;

    // Administrator connects with control and switches to watching only.
    let url = s.ws(&format!("/ws/view/{id}?token={}", s.admin));
    let viewer_task = tokio::spawn(async move { connect_async(url).await.unwrap().0 });
    let (mut host, view_only) = accept_session(&s, &mut agent, &id, &secret).await;
    assert!(!view_only);
    let mut viewer = viewer_task.await.unwrap();
    assert_eq!(
        next_mode(&mut viewer).await,
        (false, false),
        "starts in control, switchable"
    );

    send(&mut viewer, &SessionMsg::SetViewOnly { view_only: true }).await;
    assert_eq!(next_mode(&mut viewer).await, (true, false));
    assert_eq!(
        next_json::<SessionMsg>(&mut host).await,
        SessionMsg::SetViewOnly { view_only: true },
        "host is told"
    );
    assert_eq!(
        s.overview().await.sessions[0]["view_only"],
        true,
        "admin page shows the new mode"
    );
    // Input is now dropped by the relay; the ack still arrives.
    let key = SessionMsg::Input {
        event: InputEvent::Key {
            key: "Enter".into(),
            down: true,
        },
    };
    send(&mut viewer, &key).await;
    send(&mut viewer, &SessionMsg::Ack { seq: 1 }).await;
    assert_eq!(
        next_json::<SessionMsg>(&mut host).await,
        SessionMsg::Ack { seq: 1 }
    );

    // And back to control.
    send(&mut viewer, &SessionMsg::SetViewOnly { view_only: false }).await;
    assert_eq!(next_mode(&mut viewer).await, (false, false));
    assert_eq!(
        next_json::<SessionMsg>(&mut host).await,
        SessionMsg::SetViewOnly { view_only: false }
    );
    send(&mut viewer, &key).await;
    assert_eq!(next_json::<SessionMsg>(&mut host).await, key);
    drop(viewer);
    drop(host);

    // A view-only temporary link can't be switched to control.
    let api = s.api();
    let id2 = id.clone();
    let link = blocking(move || api.create_grant(&id2, 60, true, "").unwrap()).await;
    let token = farlink::net::parse_link(&link).unwrap().token;
    let url = s.ws(&format!("/ws/guest/{token}"));
    let guest_task = tokio::spawn(async move { connect_async(url).await.unwrap().0 });
    let (mut host, _) = accept_session(&s, &mut agent, &id, &secret).await;
    let mut guest = guest_task.await.unwrap();
    assert_eq!(next_mode(&mut guest).await, (true, true), "locked");
    send(&mut guest, &SessionMsg::SetViewOnly { view_only: false }).await;
    assert_eq!(next_mode(&mut guest).await, (true, true), "still view-only");
    send(&mut guest, &key).await;
    send(&mut guest, &SessionMsg::Ack { seq: 2 }).await;
    assert_eq!(
        next_json::<SessionMsg>(&mut host).await,
        SessionMsg::Ack { seq: 2 },
        "no switch and no input reached the host"
    );
}

async fn session_rtt(s: &TestServer) -> serde_json::Value {
    s.overview().await.sessions[0]["rtt_ms"].clone()
}

#[tokio::test]
async fn the_sessions_list_shows_each_connections_round_trip() {
    let s = start_server().await;
    let (mut agent, id, secret) = fake_host(&s).await;
    let url = s.ws(&format!("/ws/view/{id}?token={}", s.admin));
    let viewer_task = tokio::spawn(async move { connect_async(url).await.unwrap().0 });
    let (mut host, _) = accept_session(&s, &mut agent, &id, &secret).await;
    let mut viewer = viewer_task.await.unwrap();
    let _hello: SessionMsg = next_json(&mut viewer).await;
    assert_eq!(
        session_rtt(&s).await,
        serde_json::Value::Null,
        "nothing measured yet"
    );

    // Relay path: the relay reads the host's timing on its way to the viewer.
    let timing = SessionMsg::Timing {
        capture_ms: 2.0,
        encode_ms: 4.0,
        rtt_ms: Some(48.0),
        pace_fps: None,
    };
    send(&mut host, &timing).await;
    assert_eq!(next_json::<SessionMsg>(&mut viewer).await, timing);
    assert_eq!(session_rtt(&s).await, 48.0);

    // Direct path: the host tells the relay alone; the viewer never sees it.
    send(&mut host, &SessionMsg::PathSwitch { direct: true }).await;
    assert_eq!(
        next_json::<SessionMsg>(&mut viewer).await,
        SessionMsg::PathSwitch { direct: true }
    );
    assert_eq!(
        session_rtt(&s).await,
        serde_json::Value::Null,
        "the old path's number is dropped"
    );
    send(&mut host, &SessionMsg::Latency { rtt_ms: 12.0 }).await;
    let notice = SessionMsg::Notice {
        text: "next".into(),
    };
    send(&mut host, &notice).await;
    assert_eq!(
        next_json::<SessionMsg>(&mut viewer).await,
        notice,
        "latency not forwarded"
    );
    assert_eq!(session_rtt(&s).await, 12.0);
}

/// Built-in HTTPS with certificate files: the web page and a WebSocket upgrade
/// work over TLS.
#[tokio::test]
async fn https_with_certificate_files() {
    use farlink::config::Tls;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let dir = farlink::util::unique_temp_dir("farlink-tls");
    let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    std::fs::write(dir.join("cert.pem"), cert.cert.pem()).unwrap();
    std::fs::write(dir.join("key.pem"), cert.key_pair.serialize_pem()).unwrap();
    let tls = Tls::Files {
        cert: dir.join("cert.pem"),
        key: dir.join("key.pem"),
    };

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let url = format!("https://localhost:{port}");
    let cfg = ServerConfig {
        public_url: url.clone(),
        bind: format!("127.0.0.1:{port}"),
        data_dir: dir.clone(),
        releases_dir: dir.join("releases"),
        tls: tls.clone(),
        update_from_github: None,
        stun_port: 0,
        extra_stun_servers: Vec::new(),
        agent_ping: None,
        audit: Default::default(),
        ..Default::default()
    };
    let (relay, _) = Relay::new(cfg).unwrap();
    let tls_listener = farlink::tls::listen(listener, &tls, &dir).unwrap();
    tokio::spawn(farlink::server::serve(relay, tls_listener));

    // A client that trusts only our self-signed certificate.
    let mut roots = rustls::RootCertStore::empty();
    roots.add(cert.cert.der().clone()).unwrap();
    let client = Arc::new(
        rustls::ClientConfig::builder_with_provider(Arc::new(
            rustls::crypto::aws_lc_rs::default_provider(),
        ))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots.clone())
        .with_no_client_auth(),
    );

    // A silent client must not block others (handshakes run separately).
    let _idle = TcpStream::connect(("127.0.0.1", port)).await.unwrap();

    // The admin page over HTTPS.
    let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let mut tls_stream = tokio_rustls::TlsConnector::from(client.clone())
        .connect(name, tcp)
        .await
        .unwrap();
    tls_stream
        .write_all(b"GET / HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .unwrap();
    let mut page = String::new();
    tls_stream.read_to_string(&mut page).await.unwrap();
    assert!(
        page.starts_with("HTTP/1.1 200"),
        "{}",
        &page[..page.len().min(200)]
    );
    let group = tls_stream.get_ref().1.negotiated_key_exchange_group();
    assert_eq!(
        group.map(|g| g.name()),
        Some(rustls::NamedGroup::X25519MLKEM768),
        "post-quantum key exchange"
    );

    // A program from before the post-quantum key exchange still gets in.
    let mut before = rustls::crypto::aws_lc_rs::default_provider();
    before.kx_groups = vec![rustls::crypto::aws_lc_rs::kx_group::X25519];
    let old_client = rustls::ClientConfig::builder_with_provider(Arc::new(before))
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots.clone())
        .with_no_client_auth();
    let tcp = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let name = rustls::pki_types::ServerName::try_from("localhost").unwrap();
    let old_stream = tokio_rustls::TlsConnector::from(Arc::new(old_client))
        .connect(name, tcp)
        .await
        .unwrap();
    let group = old_stream.get_ref().1.negotiated_key_exchange_group();
    assert_eq!(group.map(|g| g.name()), Some(rustls::NamedGroup::X25519));

    // A WebSocket (what hosts and viewers use) over TLS.
    let (ws, resp) = tokio_tungstenite::connect_async_tls_with_config(
        format!("wss://localhost:{port}/ws/agent"),
        None,
        false,
        Some(tokio_tungstenite::Connector::Rustls(client)),
    )
    .await
    .unwrap();
    assert_eq!(resp.status(), 101);
    drop(ws);

    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn bad_certificate_files_are_reported() {
    let dir = farlink::util::unique_temp_dir("farlink-tls-bad");
    std::fs::write(dir.join("cert.pem"), "not a certificate").unwrap();
    std::fs::write(dir.join("key.pem"), "not a key").unwrap();
    let err =
        farlink::tls::config_from_files(&dir.join("cert.pem"), &dir.join("key.pem")).unwrap_err();
    assert!(format!("{err:#}").contains("cert.pem"), "{err:#}");
    let _ = std::fs::remove_dir_all(dir);
}

/// A fake GitHub serving one release: `/repos/o/farlink/releases/latest`, the
/// program files and `SHA256SUMS.txt` (whose entry for `tamper` is wrong).
async fn fake_github(version: &str, tamper: Option<&'static str>) -> String {
    use axum::extract::Path as P;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let names = [
        "farlink-linux-x86_64",
        "farlink-host-linux-x86_64",
        "farlink-server-linux-x86_64",
        "farlink-linux-arm64",
        "farlink-host-linux-arm64",
        "farlink-windows-x86_64.exe",
        "farlink-host-windows-x86_64.exe",
    ];
    let body = |n: &str| format!("{n} {version}").into_bytes();
    let mut sums = String::new();
    for n in names {
        let hash = if Some(n) == tamper {
            "00".repeat(32)
        } else {
            farlink::util::sha256_hex(&body(n))
        };
        sums.push_str(&format!("{hash}  {n}\n"));
    }
    let mut assets: Vec<_> = names
        .iter()
        .map(|n| serde_json::json!({"name": n, "browser_download_url": format!("{base}/dl/{n}")}))
        .collect();
    assets.push(serde_json::json!({"name": "SHA256SUMS.txt", "browser_download_url": format!("{base}/dl/SHA256SUMS.txt")}));
    let release = serde_json::json!({"tag_name": format!("v{version}"), "draft": false, "prerelease": false, "assets": assets});
    let version = version.to_string();
    let app = axum::Router::new()
        .route(
            "/repos/o/farlink/releases/latest",
            axum::routing::get(move || async move { axum::Json(release) }),
        )
        .route(
            "/dl/{name}",
            axum::routing::get(move |P(name): P<String>| {
                let (sums, version) = (sums.clone(), version.clone());
                async move {
                    if name == "SHA256SUMS.txt" {
                        sums.into_bytes()
                    } else {
                        format!("{name} {version}").into_bytes()
                    }
                }
            }),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    base
}

#[tokio::test]
async fn server_updates_itself_and_publishes_from_github() {
    use farlink::server_update::{apply, fetch_latest};
    let api = fake_github("0.9.0", None).await;
    let dir = farlink::util::unique_temp_dir("farlink-selfupd");
    let (releases, exe) = (dir.join("releases"), dir.join("farlink-server"));
    std::fs::write(&exe, b"old server").unwrap();
    let (r, e) = (releases.clone(), exe.clone());
    let done = blocking(move || {
        let latest = fetch_latest(&api, "o/farlink").unwrap();
        assert_eq!(latest.version, "0.9.0");
        // Someone connects while it downloads: nothing changes, it waits.
        let asked = std::cell::Cell::new(0);
        let busy_later = || {
            asked.set(asked.get() + 1);
            asked.get() == 1
        };
        let server = Some((e.as_path(), "x86_64-unknown-linux-gnu"));
        let waits = apply(&latest, "0.1.0", Some("0.1.0"), &r, server, &busy_later).unwrap();
        assert!(waits.waits && !waits.server_replaced && waits.published.is_none());
        assert_eq!(asked.get(), 2, "asked before downloading and again after");
        assert_eq!(std::fs::read(&e).unwrap(), b"old server");
        assert!(!r.join("version.txt").exists(), "nothing published");
        apply(&latest, "0.1.0", Some("0.1.0"), &r, server, &|| true).unwrap()
    })
    .await;
    assert!(done.server_replaced);
    assert_eq!(done.published.as_deref(), Some("0.9.0"));
    assert_eq!(
        std::fs::read(&exe).unwrap(),
        b"farlink-server-linux-x86_64 0.9.0"
    );
    assert_eq!(
        std::fs::read_to_string(releases.join("version.txt"))
            .unwrap()
            .trim(),
        "0.9.0"
    );
    for (t, f, asset) in [
        (
            "x86_64-unknown-linux-gnu",
            "farlink-host",
            "farlink-host-linux-x86_64",
        ),
        (
            "aarch64-unknown-linux-gnu",
            "farlink",
            "farlink-linux-arm64",
        ),
        (
            "x86_64-pc-windows-gnu",
            "farlink-host.exe",
            "farlink-host-windows-x86_64.exe",
        ),
    ] {
        assert_eq!(
            std::fs::read(releases.join(t).join(f)).unwrap(),
            format!("{asset} 0.9.0").into_bytes()
        );
    }
    assert!(
        !releases
            .join("x86_64-unknown-linux-gnu/farlink-server")
            .exists(),
        "server is not offered to computers"
    );

    // A tampered file: nothing at all changes (not the server, not the releases).
    let api = fake_github("1.0.0", Some("farlink-host-windows-x86_64.exe")).await;
    let (r, e) = (releases.clone(), exe.clone());
    let err = blocking(move || {
        let latest = fetch_latest(&api, "o/farlink").unwrap();
        apply(
            &latest,
            "0.9.0",
            Some("0.9.0"),
            &r,
            Some((&e, "x86_64-unknown-linux-gnu")),
            &|| true,
        )
        .unwrap_err()
    })
    .await;
    assert!(format!("{err:#}").contains("checksum"), "{err:#}");
    assert_eq!(
        std::fs::read(&exe).unwrap(),
        b"farlink-server-linux-x86_64 0.9.0"
    );
    assert_eq!(
        std::fs::read_to_string(releases.join("version.txt"))
            .unwrap()
            .trim(),
        "0.9.0"
    );
    let _ = std::fs::remove_dir_all(dir);
}

#[tokio::test]
async fn overview_shows_relay_version_and_update_check_is_admin_only() {
    let ts = start_server().await;
    let (url, admin) = (ts.url.clone(), ts.admin.clone());
    blocking(move || {
        let get = |token: &str| -> serde_json::Value {
            ureq::get(format!("{url}/api/overview"))
                .header("Authorization", format!("Bearer {token}"))
                .call()
                .unwrap()
                .body_mut()
                .read_json()
                .unwrap()
        };
        let post = |token: &str| match ureq::post(format!("{url}/api/server/check-update"))
            .header("Authorization", format!("Bearer {token}"))
            .send_empty()
        {
            Ok(r) => r.status().as_u16(),
            Err(ureq::Error::StatusCode(c)) => c,
            Err(e) => panic!("{e}"),
        };
        let o = get(&admin);
        assert_eq!(o["server_version"], farlink::VERSION);
        assert_eq!(o["server_update"]["version"], farlink::VERSION);
        assert!(
            o["server_update"]["source"].is_null(),
            "no GitHub repository set"
        );
        assert!(
            o["server_update"]["last_update"].is_null(),
            "first start is not an update"
        );
        assert_eq!(post("not-a-session"), 401);
        assert_eq!(
            post(&admin),
            400,
            "automatic updates are off: nothing to check"
        );
    })
    .await;
    // Turned on: the request wakes the update loop and shows "checking".
    ts.relay
        .set_update_status(|s| s.source = Some("o/farlink".into()));
    let (url, admin) = (ts.url.clone(), ts.admin.clone());
    let checking = blocking(move || {
        let r = ureq::post(format!("{url}/api/server/check-update"))
            .header("Authorization", format!("Bearer {admin}"))
            .send_empty();
        assert_eq!(r.unwrap().status().as_u16(), 200);
        let o: serde_json::Value = ureq::get(format!("{url}/api/overview"))
            .header("Authorization", format!("Bearer {admin}"))
            .call()
            .unwrap()
            .body_mut()
            .read_json()
            .unwrap();
        o["server_update"]["checking"].as_bool()
    })
    .await;
    assert_eq!(checking, Some(true));
    tokio::time::timeout(Duration::from_secs(1), ts.relay.update_now.notified())
        .await
        .expect("update loop woken");
}

/// Status code of a preview request with this sign-in token ("" = none).
async fn preview_status(s: &TestServer, machine: &str, token: &str) -> u16 {
    let url = format!("{}/api/machines/{machine}/preview", s.url);
    let token = token.to_string();
    blocking(move || {
        let mut req = ureq::get(&url);
        if !token.is_empty() {
            req = req.header("Authorization", &format!("Bearer {token}"));
        }
        match req.call() {
            Ok(r) => r.status().as_u16(),
            Err(ureq::Error::StatusCode(c)) => c,
            Err(e) => panic!("{e}"),
        }
    })
    .await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn real_helper_sends_previews_of_every_screen() {
    let s = start_server().await;
    let cfg_dir = farlink::util::unique_temp_dir("farlink-e2e-host");
    let cfg = HostConfig {
        server_url: s.url.clone(),
        enroll_token: Some(s.relay.enroll_token()),
        machine_id: None,
        secret: None,
        install_id: None,
    };
    tokio::spawn(run_agent(
        cfg_dir.join("host.json"),
        cfg,
        HostOptions {
            demo: true,
            no_update: true,
        },
    ));
    let mut id = None;
    for _ in 0..50 {
        if let Some(m) = s.overview().await.machines.iter().find(|m| m.online) {
            id = Some(m.machine.id.clone());
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let id = id.expect("host never came online");

    let (api, pc) = (s.api(), id.clone());
    let p = blocking(move || api.preview(&pc).unwrap()).await;
    assert!(p.taken > 0);
    let frames = farlink::net::decode_preview(&p);
    let sizes: Vec<_> = frames
        .iter()
        .map(|(i, f)| (*i, f.width, f.height))
        .collect();
    assert_eq!(
        sizes,
        vec![(0, 480, 270), (1, 480, 384)],
        "both demo screens, scaled down"
    );
    // "Take screenshot": one screen at full size.
    let (api, pc) = (s.api(), id.clone());
    let shot = blocking(move || api.screenshot(&pc, 1).unwrap()).await;
    assert_eq!((shot.width, shot.height), (1280, 1024));
    let (api, pc) = (s.api(), id.clone());
    assert!(
        blocking(move || api.screenshot(&pc, 7)).await.is_err(),
        "no such screen"
    );
    // No viewing session was opened for it.
    assert!(s.overview().await.sessions.is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn previews_follow_access_rules_and_are_shared_briefly() {
    let s = start_server().await;
    let (base, admin) = (s.url.clone(), s.admin.clone());
    let created: serde_json::Value = blocking(move || {
        ureq::post(&format!("{base}/api/users"))
            .header("Authorization", &format!("Bearer {admin}"))
            .send_json(
                serde_json::json!({"name": "Anna", "login": "anna", "password": "anna-pass-1"}),
            )
            .unwrap()
            .body_mut()
            .read_json()
            .unwrap()
    })
    .await;
    let_users_in(&s).await;
    let anna_token = created["install_url"]
        .as_str()
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_string();
    let (mut anna_agent, anna_pc, _) = fake_host_with(&s, &anna_token, "ANNA-PC").await;
    let (mut office_agent, office_pc, _) =
        fake_host_with(&s, &s.relay.enroll_token(), "OFFICE").await;
    let url = s.url.clone();
    let anna =
        blocking(move || farlink::net::Api::login(&url, "anna", "anna-pass-1").unwrap()).await;

    // Nobody signed in, and Anna for someone else's computer: refused before the host is asked.
    assert_eq!(preview_status(&s, &office_pc, "").await, 401);
    assert_eq!(preview_status(&s, &office_pc, &anna).await, 403);
    assert_eq!(preview_status(&s, "no-such-pc", &s.admin).await, 403);
    assert!(
        tokio::time::timeout(Duration::from_millis(300), office_agent.next())
            .await
            .is_err(),
        "the office computer was not asked for pictures"
    );

    // Anna's own computer: the relay asks it and passes the answer on.
    let api = farlink::net::Api {
        server: s.url.clone(),
        token: anna.clone(),
    };
    let pc = anna_pc.clone();
    let request = tokio::spawn(async move { blocking(move || api.preview(&pc)).await });
    let AgentMsg::PreviewRequest { req, full: None } = next_json::<AgentMsg>(&mut anna_agent).await
    else {
        panic!("expected preview_request")
    };
    // Another computer can't answer in its place.
    let fake = farlink::proto::PreviewShot {
        index: 0,
        width: 1,
        height: 1,
        jpeg: "AAAA".into(),
    };
    send(
        &mut office_agent,
        &AgentMsg::Preview {
            req,
            shots: vec![fake.clone(), fake],
        },
    )
    .await;
    let shot = farlink::proto::PreviewShot {
        index: 0,
        width: 2,
        height: 2,
        jpeg: "/9j/".into(),
    };
    tokio::time::sleep(Duration::from_millis(100)).await;
    send(
        &mut anna_agent,
        &AgentMsg::Preview {
            req,
            shots: vec![shot.clone()],
        },
    )
    .await;
    let p = request.await.unwrap().unwrap();
    assert_eq!(
        p.shots,
        vec![shot.clone()],
        "the real computer's answer, not the impostor's"
    );

    // Asked again right away (the admin looking too): served from the relay, the computer isn't bothered.
    let api = s.api();
    let pc = anna_pc.clone();
    let again = blocking(move || api.preview(&pc).unwrap()).await;
    assert_eq!(again.shots, vec![shot]);
    assert!(
        tokio::time::timeout(Duration::from_millis(300), anna_agent.next())
            .await
            .is_err(),
        "no second request"
    );

    // Offline computers have no preview.
    drop(office_agent);
    for _ in 0..50 {
        if !s.relay.is_online(&office_pc) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(preview_status(&s, &office_pc, &s.admin).await, 503);
    let api = s.api();
    let err = blocking(move || api.preview(&office_pc).unwrap_err()).await;
    assert!(err.to_string().contains("offline"), "{err}");
}

/// Next copied text the viewer gets.
async fn next_clip(ws: &mut Ws) -> String {
    loop {
        if let SessionMsg::Clipboard { text } = next_json::<SessionMsg>(ws).await {
            return text;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn copied_text_goes_both_ways_in_control_sessions_only() {
    use farlink::clipboard::{demo_get, demo_set};
    let s = start_server().await;
    let cfg_dir = farlink::util::unique_temp_dir("farlink-e2e-clipboard");
    let cfg = HostConfig {
        server_url: s.url.clone(),
        enroll_token: Some(s.relay.enroll_token()),
        machine_id: None,
        secret: None,
        install_id: None,
    };
    tokio::spawn(run_agent(
        cfg_dir.join("host.json"),
        cfg,
        HostOptions {
            demo: true,
            no_update: true,
        },
    ));
    let mut id = None;
    for _ in 0..50 {
        if let Some(m) = s.overview().await.machines.iter().find(|m| m.online) {
            id = Some(m.machine.id.clone());
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let id = id.expect("online");
    let (mut viewer, _) = connect_async(s.ws(&format!("/ws/view/{id}?token={}", s.admin)))
        .await
        .unwrap();
    let _hello: SessionMsg = next_json(&mut viewer).await;
    send(&mut viewer, &SessionMsg::Watch { monitors: vec![] }).await;

    let wait_remote = |want: &'static str| async move {
        for _ in 0..50 {
            if demo_get().as_deref() == Some(want) {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        false
    };

    // Viewer -> remote computer.
    send(
        &mut viewer,
        &SessionMsg::Clipboard {
            text: "copied on my PC ✓".into(),
        },
    )
    .await;
    assert!(wait_remote("copied on my PC ✓").await);
    // Remote computer -> viewer (what the viewer just sent is not echoed).
    demo_set("copied on the remote PC");
    assert_eq!(next_clip(&mut viewer).await, "copied on the remote PC");

    // Only watching: nothing in either direction.
    send(&mut viewer, &SessionMsg::SetViewOnly { view_only: true }).await;
    assert_eq!(next_mode(&mut viewer).await, (true, false));
    send(
        &mut viewer,
        &SessionMsg::Clipboard {
            text: "must not arrive".into(),
        },
    )
    .await;
    demo_set("secret while watching");
    let leaked = tokio::time::timeout(Duration::from_millis(1500), next_clip(&mut viewer)).await;
    assert!(
        leaked.is_err(),
        "view-only session got copied text: {leaked:?}"
    );
    assert_eq!(demo_get().as_deref(), Some("secret while watching"));

    // Control again: only text copied from now on is shared.
    send(&mut viewer, &SessionMsg::SetViewOnly { view_only: false }).await;
    assert_eq!(next_mode(&mut viewer).await, (false, false));
    tokio::time::sleep(Duration::from_millis(800)).await;
    demo_set("after switching back");
    assert_eq!(next_clip(&mut viewer).await, "after switching back");
}

/// Status of a sign-in attempt straight over HTTP.
fn login_status(base: &str, username: &str, password: &str) -> u16 {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into();
    agent
        .post(&format!("{base}/api/login"))
        .send_json(serde_json::json!({"username": username, "password": password}))
        .map(|r| r.status().as_u16())
        .unwrap_or(0)
}

/// Guesses sent all at once wait for their turn at the password check; those
/// that were already waiting when the limit was reached must not be checked.
#[tokio::test(flavor = "multi_thread")]
async fn a_burst_of_guesses_gets_no_more_tries_than_the_limit() {
    let s = start_server().await;
    let guesses: Vec<_> = (0..farlink::guard::PER_ADDRESS * 4)
        .map(|i| {
            let base = s.url.clone();
            // `blocking` starts only when awaited: a task of its own each.
            tokio::spawn(blocking(move || {
                login_status(&base, "", &format!("guess-{i}"))
            }))
        })
        .collect();
    let mut checked = 0;
    for g in guesses {
        checked += usize::from(g.await.unwrap() == 401);
    }
    // One more may be under way in the other slot when the limit is reached.
    assert!(
        checked <= farlink::guard::PER_ADDRESS + 1,
        "{checked} guesses were checked"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn password_guessing_is_stopped() {
    let s = start_server().await;
    let (base, admin) = (s.url.clone(), s.admin.clone());
    blocking(move || {
        ureq::post(&format!("{base}/api/users"))
            .header("Authorization", &format!("Bearer {admin}"))
            .send_json(
                serde_json::json!({"name": "Anna", "login": "anna", "password": "anna-pass-1"}),
            )
            .unwrap();
    })
    .await;
    let_users_in(&s).await;
    // Guesses sent all at once are counted too (the delay alone would not stop them).
    let guesses: Vec<_> = (0..farlink::guard::PER_ADDRESS)
        .map(|i| {
            let base = s.url.clone();
            blocking(move || login_status(&base, "anna", &format!("guess-{i}")))
        })
        .collect();
    for g in guesses {
        assert_eq!(g.await, 401);
    }
    let base = s.url.clone();
    assert_eq!(
        blocking(move || login_status(&base, "anna", "anna-pass-1")).await,
        429,
        "even the right password waits now"
    );
    let base = s.url.clone();
    assert_eq!(
        blocking(move || login_status(&base, "", "whatever")).await,
        429,
        "the address is blocked for every name"
    );
    // A token that is far too long is not even checked.
    let base = s.url.clone();
    s.relay.reset_login_guard();
    assert_eq!(
        blocking(move || login_status(&base, "anna", &"x".repeat(100_000))).await,
        401
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pages_carry_browser_protections_and_hide_computer_names() {
    let s = start_server().await;
    let base = s.url.clone();
    let (headers, body) = blocking(move || {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .into();
        let mut r = agent.get(&format!("{base}/view/abc123")).call().unwrap();
        let h: Vec<(String, String)> = r
            .headers()
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_str().unwrap_or("").to_string()))
            .collect();
        (h, r.body_mut().read_to_string().unwrap())
    })
    .await;
    let get = |k: &str| {
        headers
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    assert_eq!(get("x-frame-options"), "DENY");
    assert_eq!(get("x-content-type-options"), "nosniff");
    assert_eq!(get("referrer-policy"), "no-referrer");
    assert!(get("content-security-policy").contains("frame-ancestors 'none'"));
    assert!(
        body.contains(r#""name":"""#),
        "no computer name for someone not signed in"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_password_ends_that_persons_open_screens() {
    let s = start_server().await;
    let (base, admin) = (s.url.clone(), s.admin.clone());
    let created: serde_json::Value = blocking(move || {
        ureq::post(&format!("{base}/api/users"))
            .header("Authorization", &format!("Bearer {admin}"))
            .send_json(
                serde_json::json!({"name": "Anna", "login": "anna", "password": "anna-pass-1"}),
            )
            .unwrap()
            .body_mut()
            .read_json()
            .unwrap()
    })
    .await;
    let_users_in(&s).await;
    let (uid, enroll) = (
        created["id"].as_str().unwrap().to_string(),
        created["install_url"]
            .as_str()
            .unwrap()
            .rsplit('/')
            .next()
            .unwrap()
            .to_string(),
    );
    let (mut agent, pc, secret) = fake_host_with(&s, &enroll, "ANNA-PC").await;
    let anna = mine_token(&s).await;
    let url = s.ws(&format!("/ws/view/{pc}?token={anna}"));
    let viewer_task = tokio::spawn(async move { connect_async(url).await.unwrap().0 });
    let (_host, _) = accept_session(&s, &mut agent, &pc, &secret).await;
    let mut viewer = viewer_task.await.unwrap();

    let (base, admin) = (s.url.clone(), s.admin.clone());
    blocking(move || {
        ureq::post(&format!("{base}/api/users/{uid}/password"))
            .header("Authorization", &format!("Bearer {admin}"))
            .send_json(serde_json::json!({"password": "anna-pass-2"}))
            .unwrap();
    })
    .await;
    let reason = loop {
        if let SessionMsg::Closed { reason } = next_json::<SessionMsg>(&mut viewer).await {
            break reason;
        }
    };
    assert!(reason.contains("password was changed"), "{reason}");
    let api = farlink::net::Api {
        server: s.url.clone(),
        token: anna,
    };
    assert!(
        blocking(move || api.overview().is_err()).await,
        "old sign-in is gone too"
    );
}

/// A real helper comes online; returns its machine id.
#[tokio::test]
async fn disk_health_is_reported_kept_and_forgotten_with_the_computer() {
    use farlink::disk_health::{Level, demo_disks};
    let s = start_server().await;
    // A real (demo) helper reports its disks right after connecting.
    let id = real_helper(&s).await;
    let mut report = None;
    for _ in 0..100 {
        report = s
            .overview()
            .await
            .machines
            .iter()
            .find(|m| m.machine.id == id)
            .and_then(|m| m.disk_health.clone());
        if report.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let report = report.expect("the demo host reports disk health");
    assert_eq!(
        report.level,
        Level::Watch,
        "the demo hard disk has a few errors"
    );
    assert_eq!(report.disks.len(), 2);
    assert_eq!(report.disks[0].disk, demo_disks()[0]);

    // A fake host sends two readings; the second has more errors.
    let (mut agent, pc, _) = fake_host(&s).await;
    let mut disks = demo_disks();
    send(
        &mut agent,
        &AgentMsg::DiskHealth {
            disks: disks.clone(),
        },
    )
    .await;
    disks[1].read_errors = Some(9);
    send(
        &mut agent,
        &AgentMsg::DiskHealth {
            disks: disks.clone(),
        },
    )
    .await;
    let level = |o: &Overview| {
        o.machines
            .iter()
            .find(|m| m.machine.id == pc)
            .and_then(|m| m.disk_health.as_ref().map(|r| r.level))
    };
    let mut seen = None;
    for _ in 0..100 {
        seen = level(&s.overview().await);
        if seen.is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    // Both readings fell on the same day: one point, so not yet "rising".
    assert_eq!(seen, Some(Level::Watch));

    // Offline: still shown (the last check), and still there after a relay restart.
    drop(agent);
    for _ in 0..100 {
        if !s
            .overview()
            .await
            .machines
            .iter()
            .find(|m| m.machine.id == pc)
            .unwrap()
            .online
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(level(&s.overview().await), Some(Level::Watch));
    let cfg = s.relay.cfg.clone();
    let again = blocking(move || {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let cfg = farlink::config::ServerConfig {
            bind: listener.local_addr().unwrap().to_string(),
            ..cfg
        };
        let (r, _) = Relay::new(cfg).unwrap();
        farlink::server::overview(&r)
    })
    .await;
    let kept = again
        .machines
        .iter()
        .find(|m| m.machine.id == pc)
        .unwrap()
        .disk_health
        .clone()
        .unwrap();
    assert_eq!(kept.disks[1].disk.read_errors, Some(9));

    // Removing the computer forgets its disks.
    let (base, admin, id2) = (s.url.clone(), s.admin.clone(), pc.clone());
    blocking(move || {
        ureq::delete(&format!("{base}/api/machines/{id2}"))
            .header("Authorization", &format!("Bearer {admin}"))
            .call()
            .unwrap();
    })
    .await;
    let saved = std::fs::read_to_string(s.relay.cfg.data_dir.join("disk-health.json")).unwrap();
    assert!(!saved.contains(&pc), "removed computer forgotten: {saved}");
    assert!(saved.contains(&id), "the other computer stays");
}

#[tokio::test]
async fn ups_batteries_are_reported_judged_kept_and_forgotten() {
    use farlink::disk_health::Level;
    use farlink::ups::{TestResult, demo_ups};
    let s = start_server().await;
    // A real (demo) helper reports its UPS right after connecting.
    let id = real_helper(&s).await;
    let o = wait_overview(&s, |o| {
        o.machines
            .iter()
            .any(|m| m.machine.id == id && m.ups.is_some())
    })
    .await;
    let r = o
        .machines
        .iter()
        .find(|m| m.machine.id == id)
        .unwrap()
        .ups
        .clone()
        .unwrap();
    assert_eq!(r.level, Level::Ok);
    assert_eq!(r.units[0].ups, demo_ups());

    // A fake host: a computer without a UPS shows none.
    let (mut agent, pc, _) = fake_host(&s).await;
    send(&mut agent, &AgentMsg::Ups { units: vec![] }).await;
    let ups_of = |o: &Overview| {
        o.machines
            .iter()
            .find(|m| m.machine.id == pc)
            .and_then(|m| m.ups.clone())
    };
    // Then one is plugged in, the power goes and comes back.
    let ups = demo_ups();
    send(
        &mut agent,
        &AgentMsg::Ups {
            units: vec![ups.clone()],
        },
    )
    .await;
    let mut cut = ups.clone();
    cut.on_battery = true;
    cut.charge = Some(81);
    send(&mut agent, &AgentMsg::Ups { units: vec![cut] }).await;
    let o = wait_overview(&s, |o| ups_of(o).is_some_and(|r| r.units[0].ups.on_battery)).await;
    assert!(ups_of(&o).unwrap().units[0].on_battery_since.is_some());
    // Back on mains, and the self-test failed: replace the battery.
    let mut bad = ups.clone();
    bad.test = Some(TestResult::Error);
    send(&mut agent, &AgentMsg::Ups { units: vec![bad] }).await;
    let o = wait_overview(&s, |o| ups_of(o).is_some_and(|r| r.level == Level::Replace)).await;
    let r = ups_of(&o).unwrap();
    assert!(!r.units[0].ups.on_battery);
    assert_eq!(r.units[0].outages.len(), 1, "the power cut is kept");
    assert_eq!(r.units[0].outages[0].lowest, Some(81));
    assert_eq!(
        r.units[0].reasons,
        ["the battery failed the UPS's last self-test"]
    );
    assert_eq!(r.units[0].warning, None, "shuts down at 60%: fine");

    // The computer would run the UPS down to 10%: a warning beside the
    // battery's own verdict, kept apart from it.
    let mut late = ups.clone();
    late.test = Some(TestResult::Error);
    late.shutdown_at = Some(10);
    send(&mut agent, &AgentMsg::Ups { units: vec![late] }).await;
    let o = wait_overview(&s, |o| {
        ups_of(o).is_some_and(|r| r.units[0].warning.is_some())
    })
    .await;
    let r = ups_of(&o).unwrap();
    assert!(
        r.units[0]
            .warning
            .as_deref()
            .unwrap()
            .contains("only at 10%")
    );
    assert_eq!(r.units[0].reasons.len(), 1, "not a battery reason");
    assert_eq!(r.level, Level::Replace);

    // Offline: still shown, and still there after a relay restart.
    drop(agent);
    wait_overview(&s, |o| {
        o.machines.iter().any(|m| m.machine.id == pc && !m.online)
    })
    .await;
    assert_eq!(
        ups_of(&s.overview().await).map(|r| r.level),
        Some(Level::Replace)
    );
    let cfg = s.relay.cfg.clone();
    let again = blocking(move || {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let cfg = farlink::config::ServerConfig {
            bind: listener.local_addr().unwrap().to_string(),
            ..cfg
        };
        let (r, _) = Relay::new(cfg).unwrap();
        farlink::server::overview(&r)
    })
    .await;
    let kept = ups_of(&again).expect("kept over a restart");
    assert_eq!(
        (kept.level, kept.units[0].outages.len()),
        (Level::Replace, 1)
    );

    // Removing the computer forgets its UPS.
    let (base, admin, id2) = (s.url.clone(), s.admin.clone(), pc.clone());
    blocking(move || {
        ureq::delete(&format!("{base}/api/machines/{id2}"))
            .header("Authorization", &format!("Bearer {admin}"))
            .call()
            .unwrap();
    })
    .await;
    let saved = std::fs::read_to_string(s.relay.cfg.data_dir.join("ups.json")).unwrap();
    assert!(!saved.contains(&pc), "removed computer forgotten: {saved}");
    assert!(saved.contains(&id), "the other computer stays");
}

#[tokio::test]
async fn the_administrator_runs_a_ups_self_test() {
    use farlink::ups::TestResult;
    let s = start_server().await;
    let id = real_helper(&s).await;
    let test_of = |o: &Overview| {
        o.machines
            .iter()
            .find(|m| m.machine.id == id)
            .and_then(|m| m.ups.as_ref())
            .map(|r| (r.units[0].ups.test, r.units[0].test_at))
    };
    wait_overview(&s, |o| test_of(o).is_some()).await;

    // Not without signing in as an administrator.
    let base = s.url.clone();
    let path = format!("{base}/api/machines/{id}/ups-test");
    let p2 = path.clone();
    let status = blocking(move || {
        ureq::post(&p2)
            .config()
            .http_status_as_error(false)
            .build()
            .send_empty()
            .unwrap()
            .status()
            .as_u16()
    })
    .await;
    assert_eq!(status, 401);

    // Started: the demo UPS shows it running, then passed, with the time.
    let started = s.overview().await.now;
    let api = s.api();
    let id2 = id.clone();
    blocking(move || api.ups_test(&id2)).await.expect("started");
    wait_overview(&s, |o| {
        test_of(o).is_some_and(|(t, _)| t == Some(TestResult::InProgress))
    })
    .await;
    // Once more while it runs: refused, with the helper's reason.
    let api = s.api();
    let id2 = id.clone();
    let err = blocking(move || api.ups_test(&id2)).await.unwrap_err();
    assert!(
        err.to_string().contains("a self-test is running already"),
        "{err}"
    );
    let o = wait_overview(&s, |o| {
        test_of(o).is_some_and(|(t, at)| {
            t == Some(TestResult::Passed) && at.is_some_and(|at| at >= started)
        })
    })
    .await;
    assert_eq!(
        o.machines
            .iter()
            .find(|m| m.machine.id == id)
            .unwrap()
            .ups
            .as_ref()
            .unwrap()
            .level,
        farlink::disk_health::Level::Ok
    );

    // Both clicks are in the audit log, the refused one with its reason.
    let audit: Vec<serde_json::Value> = std::fs::read_dir(s.relay.cfg.data_dir.join("audit"))
        .unwrap()
        .flat_map(|f| {
            std::fs::read_to_string(f.unwrap().path())
                .unwrap_or_default()
                .lines()
                .map(String::from)
                .collect::<Vec<_>>()
        })
        .filter_map(|l| serde_json::from_str(&l).ok())
        .filter(|e: &serde_json::Value| e["event"] == "ups_test")
        .collect();
    assert_eq!(audit.len(), 2, "{audit:?}");
    assert!(
        audit[1]["error"]
            .as_str()
            .unwrap()
            .contains("running already")
    );

    // A helper that refuses (a power cut): the reason reaches the administrator.
    let (mut agent, pc, _) = fake_host(&s).await;
    let api = s.api();
    let pc2 = pc.clone();
    let ask = tokio::task::spawn_blocking(move || api.ups_test(&pc2));
    let req = loop {
        if let AgentMsg::UpsTest { req } = next_json(&mut agent).await {
            break req;
        }
    };
    send(
        &mut agent,
        &AgentMsg::UpsTestDone {
            req,
            error: Some("the computer runs on battery now (power cut)".into()),
        },
    )
    .await;
    let err = ask.await.unwrap().unwrap_err();
    assert!(
        err.to_string()
            .contains("Not started: the computer runs on battery now"),
        "{err}"
    );
}

/// The administrator's overview once `check` is true of it (≤ 10 s).
async fn wait_overview(s: &TestServer, check: impl Fn(&Overview) -> bool) -> Overview {
    for _ in 0..200 {
        let o = s.overview().await;
        if check(&o) {
            return o;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("the overview never showed what was expected");
}

async fn real_helper(s: &TestServer) -> String {
    let cfg_dir = farlink::util::unique_temp_dir("farlink-e2e-direct");
    let cfg = HostConfig {
        server_url: s.url.clone(),
        enroll_token: Some(s.relay.enroll_token()),
        machine_id: None,
        secret: None,
        install_id: None,
    };
    tokio::spawn(run_agent(
        cfg_dir.join("host.json"),
        cfg,
        HostOptions {
            demo: true,
            no_update: true,
        },
    ));
    for _ in 0..100 {
        if let Some(m) = s.overview().await.machines.iter().find(|m| m.online) {
            return m.machine.id.clone();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("host never came online");
}

/// Wait until `check` holds for the viewer's session state.
async fn wait_for(
    h: &farlink::net::SessionHandle,
    what: &str,
    check: impl Fn(&farlink::net::SessionShared) -> bool,
) {
    for _ in 0..300 {
        if check(&h.shared.lock().unwrap()) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let sh = h.shared.lock().unwrap();
    panic!(
        "{what}: never happened (route {:?}, state {:?})",
        sh.route, sh.state
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn real_viewer_goes_direct_to_real_helper() {
    use farlink::net::{ConnState, Route, SessionHandle, Target};
    let s = start_server().await;
    let machine = real_helper(&s).await;
    let target = Target::Admin {
        server: s.url.clone(),
        token: s.admin.clone(),
        machine_id: machine.clone(),
        view_only: false,
        mcp: false,
    };
    let q = farlink::quality::Quality::preset(farlink::quality::Preset::Fast);
    let h = SessionHandle::start(target, q, false, std::sync::Arc::new(|| {}));
    wait_for(&h, "session live", |sh| sh.state == ConnState::Live).await;
    wait_for(&h, "direct path", |sh| sh.route.is_direct()).await;
    let Route::Direct { peer, .. } = h.shared.lock().unwrap().route.clone() else {
        panic!()
    };
    assert!(peer.ip().is_loopback(), "{peer}");
    assert_eq!(h.shared.lock().unwrap().route.short(), "direct (LAN)");

    // Pictures keep coming over the direct path: ask for everything again.
    for c in h.shared.lock().unwrap().canvases.values_mut() {
        *c = Default::default();
    }
    h.send(SessionMsg::Refresh);
    wait_for(&h, "both screens over the direct path", |sh| {
        sh.canvases.values().filter(|c| c.frame.is_some()).count() == 2
    })
    .await;
    // The host's round trip is measured there too.
    wait_for(&h, "timing", |sh| sh.latency.total_ms().is_some()).await;
    // The relay knows (web admin's sessions list).
    let mut direct_seen = false;
    for _ in 0..50 {
        if s.overview()
            .await
            .sessions
            .first()
            .is_some_and(|x| x["direct"] == true)
        {
            direct_seen = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(direct_seen, "sessions list shows the direct path");
    // And the round trip measured there, which only the host can tell it.
    let mut rtt_seen = false;
    for _ in 0..100 {
        let o = s.overview().await;
        if o.sessions[0]["direct"] == true && o.sessions[0]["rtt_ms"].is_number() {
            rtt_seen = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(rtt_seen, "sessions list shows the direct path's round trip");
    assert_eq!(
        s.overview().await.sessions[0]["mcp"],
        false,
        "the desktop app is not an assistant"
    );

    // The relay is still in charge: ending the session there ends it here.
    let id = s.overview().await.sessions[0]["id"]
        .as_str()
        .unwrap()
        .to_string();
    let (url, admin) = (s.url.clone(), s.admin.clone());
    blocking(move || {
        ureq::post(format!("{url}/api/sessions/{id}/end"))
            .header("Authorization", format!("Bearer {admin}"))
            .send_empty()
            .unwrap();
    })
    .await;
    wait_for(&h, "closed by the relay", |sh| {
        matches!(sh.state, ConnState::Closed(_))
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_broken_direct_path_falls_back_to_the_relay_and_comes_back() {
    use farlink::net::{ConnState, Route, SessionHandle, Target};
    let s = start_server().await;
    let machine = real_helper(&s).await;
    let target = Target::Admin {
        server: s.url.clone(),
        token: s.admin.clone(),
        machine_id: machine,
        view_only: false,
        mcp: false,
    };
    let h = SessionHandle::start(
        target,
        farlink::quality::Quality::preset(farlink::quality::Preset::Fast),
        false,
        std::sync::Arc::new(|| {}),
    );
    wait_for(&h, "direct path", |sh| {
        sh.state == ConnState::Live && sh.route.is_direct()
    })
    .await;

    // The direct path breaks (here: the viewer drops it, as when its network changes).
    h.send(SessionMsg::PathSwitch { direct: false });
    wait_for(
        &h,
        "back on the relay",
        |sh| matches!(&sh.route, Route::Relay { why: Some(w), .. } if w.contains("broke")),
    )
    .await;
    // Pictures go on through the relay: the whole screen is sent again.
    for c in h.shared.lock().unwrap().canvases.values_mut() {
        *c = Default::default();
    }
    wait_for(&h, "pictures over the relay", |sh| {
        sh.canvases.values().filter(|c| c.frame.is_some()).count() == 2
    })
    .await;
    assert!(!h.shared.lock().unwrap().route.is_direct());
    let mut relay_seen = false;
    for _ in 0..50 {
        if s.overview()
            .await
            .sessions
            .first()
            .is_some_and(|x| x["direct"] == false)
        {
            relay_seen = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(relay_seen, "the sessions list shows the relay again");

    // A few seconds later the viewer tries again, and both go direct once more.
    let broke = std::time::Instant::now();
    wait_for(&h, "direct again", |sh| sh.route.is_direct()).await;
    assert!(
        broke.elapsed() >= farlink::direct::RETRY_AFTER[0] - Duration::from_millis(500),
        "waited before trying again"
    );
    for c in h.shared.lock().unwrap().canvases.values_mut() {
        *c = Default::default();
    }
    h.send(SessionMsg::Refresh);
    wait_for(&h, "pictures over the new direct path", |sh| {
        sh.canvases.values().filter(|c| c.frame.is_some()).count() == 2
    })
    .await;
}

/// Switching the mode while on the direct path: the switch must reach the
/// relay (which tells the helper). It used to go over the direct path, where
/// the helper ignores it, so a session opened to watch could never control.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn view_only_switches_reach_the_helper_on_the_direct_path() {
    use farlink::net::{ConnState, SessionHandle, Target};
    let s = start_server().await;
    let machine = real_helper(&s).await;
    let target = Target::Admin {
        server: s.url.clone(),
        token: s.admin.clone(),
        machine_id: machine,
        view_only: true,
        mcp: false,
    };
    let h = SessionHandle::start(
        target,
        farlink::quality::Quality::preset(farlink::quality::Preset::Fast),
        true,
        std::sync::Arc::new(|| {}),
    );
    wait_for(&h, "direct path", |sh| {
        sh.state == ConnState::Live && sh.route.is_direct()
    })
    .await;
    let relay_mode = async || {
        s.overview()
            .await
            .sessions
            .first()
            .map(|x| x["view_only"] == true)
    };
    assert_eq!(relay_mode().await, Some(true));

    // Only watching: the helper answers no file requests.
    let dir = farlink::util::unique_temp_dir("farlink-e2e-mode");
    std::fs::write(dir.join("hello.txt"), "hi").unwrap();
    let path = dir.to_string_lossy().to_string();
    h.list_remote(&path);
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(
        h.shared.lock().unwrap().remote_dir.loading,
        "view-only: no answer"
    );

    // Control: the relay hears of it...
    h.set_view_only(false);
    let mut switched = false;
    for _ in 0..100 {
        if relay_mode().await == Some(false) {
            switched = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(switched, "the relay never got the switch to control");
    // ... and so does the helper: requests over the direct path are answered.
    let mut listed = false;
    for _ in 0..20 {
        h.list_remote(&path);
        tokio::time::sleep(Duration::from_millis(150)).await;
        let sh = h.shared.lock().unwrap();
        if !sh.remote_dir.loading && sh.remote_dir.entries.iter().any(|e| e.name == "hello.txt") {
            listed = true;
            break;
        }
    }
    assert!(listed, "the host still treats the session as view-only");
    assert!(
        h.shared.lock().unwrap().route.is_direct(),
        "all of this on the direct path"
    );

    // And back to watching: the helper stops answering again.
    h.set_view_only(true);
    for _ in 0..100 {
        if relay_mode().await == Some(true) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(relay_mode().await, Some(true));
    tokio::time::sleep(Duration::from_millis(300)).await;
    h.list_remote(&path);
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert!(
        h.shared.lock().unwrap().remote_dir.loading,
        "view-only again: no answer"
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// Mouse input while big pictures arrive used to cut pictures apart on the
/// direct path, so the session kept dropping to the relay and coming back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn direct_path_stays_up_under_input_and_big_pictures() {
    use farlink::net::{ConnState, SessionHandle, Target};
    use farlink::proto::InputEvent;
    let s = start_server().await;
    let machine = real_helper(&s).await;
    let target = Target::Admin {
        server: s.url.clone(),
        token: s.admin.clone(),
        machine_id: machine,
        view_only: false,
        mcp: false,
    };
    let sharp = farlink::quality::Quality::preset(farlink::quality::Preset::Sharp);
    let h = SessionHandle::start(target, sharp, false, std::sync::Arc::new(|| {}));
    wait_for(&h, "direct path", |sh| {
        sh.state == ConnState::Live && sh.route.is_direct()
    })
    .await;
    let start = std::time::Instant::now();
    let until = start + Duration::from_secs(6);
    let (mut i, mut checks) = (0u32, 0u32);
    while std::time::Instant::now() < until {
        // Every 5 ms a mouse move; every 100 ms the whole screen again (big pictures).
        let x = (i % 100) as f32 / 100.0;
        h.send(SessionMsg::Input {
            event: InputEvent::MouseMove {
                mon: (i % 2) as u8,
                x,
                y: x,
            },
        });
        if i.is_multiple_of(20) {
            h.send(SessionMsg::Refresh);
        }
        i += 1;
        tokio::time::sleep(Duration::from_millis(5)).await;
        if i.is_multiple_of(4) {
            let sh = h.shared.lock().unwrap();
            assert!(
                sh.route.is_direct(),
                "left the direct path after {:?}: {:?}",
                start.elapsed(),
                sh.route
            );
            checks += 1;
        }
    }
    assert!(checks > 100);
    assert!(
        h.shared.lock().unwrap().kbps > 100.0,
        "big pictures were flowing"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn without_stun_everything_stays_on_the_relay() {
    use farlink::net::{ConnState, Route, SessionHandle, Target};
    let s = start_server_with(|c| c.stun_port = 0).await;
    let machine = real_helper(&s).await;
    let target = Target::Admin {
        server: s.url.clone(),
        token: s.admin.clone(),
        machine_id: machine,
        view_only: false,
        mcp: false,
    };
    let h = SessionHandle::start(
        target,
        Default::default(),
        false,
        std::sync::Arc::new(|| {}),
    );
    wait_for(&h, "pictures", |sh| {
        sh.state == ConnState::Live && sh.canvases.values().any(|c| c.frame.is_some())
    })
    .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    let route = h.shared.lock().unwrap().route.clone();
    let Route::Relay { why: Some(why), .. } = route else {
        panic!("{route:?}")
    };
    assert!(why.contains("allows no direct"), "{why}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn when_no_direct_path_works_the_session_stays_on_the_relay() {
    let s = start_server().await;
    let machine = real_helper(&s).await;
    let url = s.ws(&format!("/ws/view/{machine}?token={}&view_only=0", s.admin));
    let (mut viewer, _) = connect_async(url).await.unwrap();
    // The helper offers its addresses; this viewer answers with one nobody
    // listens on (as behind a firewall that drops UDP).
    let mut offered = false;
    let silent = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
    let fake = SessionMsg::DirectOffer {
        fp: "00".repeat(32),
        addrs: vec![silent.local_addr().unwrap()],
        hard_nat: false,
        attempt: 0,
    };
    send(&mut viewer, &fake).await;
    let mut q = farlink::quality::Quality::preset(farlink::quality::Preset::Fast);
    q.max_fps = 30;
    send(&mut viewer, &SessionMsg::Quality { quality: q }).await;
    // Pictures keep coming over the relay the whole time the helper tries
    // (and after it gave up), and it never switches.
    let until =
        std::time::Instant::now() + farlink::direct::ESTABLISH_TIMEOUT + Duration::from_secs(2);
    let mut pictures_late = 0;
    while std::time::Instant::now() < until {
        let msg = tokio::time::timeout(Duration::from_secs(5), viewer.next())
            .await
            .expect("the relay path stalled")
            .unwrap()
            .unwrap();
        match msg {
            Message::Binary(b) => {
                if let Some((h, _)) = TileHeader::decode(&b)
                    && h.is_last()
                {
                    send(&mut viewer, &SessionMsg::Ack { seq: h.seq }).await;
                    if until.duration_since(std::time::Instant::now()) < Duration::from_secs(2) {
                        pictures_late += 1;
                    }
                }
                // Keep the screen changing so pictures keep coming.
                let ev = InputEvent::MouseMove {
                    mon: 0,
                    x: rand_f(),
                    y: 0.5,
                };
                send(&mut viewer, &SessionMsg::Input { event: ev }).await;
            }
            Message::Text(t) => {
                assert!(!t.contains("path_switch"), "never switched: {t}");
                offered |= t.contains(r#""t":"direct_offer""#);
            }
            _ => {}
        }
    }
    assert!(offered, "the host tried");
    assert!(
        pictures_late > 0,
        "still streaming after the direct attempt gave up"
    );
}

fn rand_f() -> f32 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .subsec_nanos() as f32
        / 1e9
}

/// Wait for a real (demo) helper enrolled with `token` to come online.
async fn helper_with(s: &TestServer, token: String, name: &str) -> String {
    let cfg_dir = farlink::util::unique_temp_dir(name);
    let cfg = HostConfig {
        server_url: s.url.clone(),
        enroll_token: Some(token),
        machine_id: None,
        secret: None,
        install_id: None,
    };
    let before: Vec<String> = s
        .overview()
        .await
        .machines
        .iter()
        .map(|m| m.machine.id.clone())
        .collect();
    tokio::spawn(run_agent(
        cfg_dir.join("host.json"),
        cfg,
        HostOptions {
            demo: true,
            no_update: true,
        },
    ));
    for _ in 0..100 {
        if let Some(m) = s
            .overview()
            .await
            .machines
            .iter()
            .find(|m| m.online && !before.contains(&m.machine.id))
        {
            return m.machine.id.clone();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("host never came online");
}

/// Run one shell command; its output and the final answer (`None`: no
/// answer within `wait`).
async fn shell(
    ws: &mut Ws,
    req: u32,
    command: &str,
    wait: Duration,
) -> (String, Option<SessionMsg>) {
    send(
        ws,
        &SessionMsg::ShellRun {
            req,
            command: command.into(),
            powershell: false,
        },
    )
    .await;
    let mut out = String::new();
    let answer = tokio::time::timeout(wait, async {
        loop {
            let Some(Ok(msg)) = ws.next().await else {
                return None;
            };
            let Message::Text(t) = msg else { continue };
            match serde_json::from_str::<SessionMsg>(&t) {
                Ok(SessionMsg::ShellOutput { req: r, text, .. }) if r == req => out.push_str(&text),
                Ok(m @ SessionMsg::ShellDone { req: r, .. }) if r == req => return Some(m),
                _ => {}
            }
        }
    })
    .await
    .ok()
    .flatten();
    (out, answer)
}

async fn open_view(s: &TestServer, path: &str) -> Ws {
    let (mut ws, _) = connect_async(s.ws(path)).await.unwrap();
    let _hello: SessionMsg = next_json(&mut ws).await;
    send(&mut ws, &SessionMsg::Watch { monitors: vec![] }).await; // no pictures needed
    ws
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_the_administrator_gets_a_shell() {
    let s = start_server().await;
    let id = helper_with(&s, s.relay.enroll_token(), "farlink-e2e-shell").await;

    // The administrator: commands run, output streams back, cd is remembered.
    let mut admin = open_view(&s, &format!("/ws/view/{id}?token={}", s.admin)).await;
    let (_, hello) = shell(&mut admin, 1, "", Duration::from_secs(10)).await;
    let Some(SessionMsg::ShellDone {
        code: None,
        error: None,
        cwd,
        ..
    }) = hello
    else {
        panic!("{hello:?}")
    };
    assert!(!cwd.is_empty(), "the first answer names the folder");
    let dir = farlink::util::unique_temp_dir("farlink-e2e-shell-cd")
        .canonicalize()
        .unwrap();
    let (_, done) = shell(
        &mut admin,
        2,
        &format!("cd '{}'", dir.display()),
        Duration::from_secs(10),
    )
    .await;
    assert!(
        matches!(&done, Some(SessionMsg::ShellDone { code: Some(0), cwd, .. }) if *cwd == dir.display().to_string()),
        "{done:?}"
    );
    let (out, done) = shell(
        &mut admin,
        3,
        "pwd; echo done; exit 4",
        Duration::from_secs(10),
    )
    .await;
    assert_eq!(out, format!("{}\ndone\n", dir.display()));
    assert!(
        matches!(done, Some(SessionMsg::ShellDone { code: Some(4), .. })),
        "{done:?}"
    );

    // Several shells on one computer, each with its own folder.
    let mut second = open_view(&s, &format!("/ws/view/{id}?token={}", s.admin)).await;
    let (out, _) = shell(&mut second, 1, "pwd", Duration::from_secs(10)).await;
    assert_ne!(
        out.trim(),
        dir.display().to_string(),
        "the second shell starts at home"
    );

    // A view-only session of the administrator: the relay drops it.
    let mut watcher = open_view(&s, &format!("/ws/view/{id}?token={}&view_only=1", s.admin)).await;
    let (out, done) = shell(&mut watcher, 1, "echo nope", Duration::from_millis(1500)).await;
    assert!(out.is_empty() && done.is_none(), "{done:?}");

    // A temporary link with control: no shell either.
    let api = s.api();
    let id2 = id.clone();
    let link = blocking(move || api.create_grant(&id2, 30, false, "").unwrap()).await;
    let guest = farlink::net::parse_link(&link).unwrap();
    let mut guest = open_view(&s, &format!("/ws/guest/{}", guest.token)).await;
    let (out, done) = shell(&mut guest, 1, "echo nope", Duration::from_millis(1500)).await;
    assert!(out.is_empty() && done.is_none(), "{done:?}");

    // A person on their own computer: the relay drops it, and the helper
    // (which hears the session isn't the administrator's) would refuse too.
    let (base, admin_token) = (s.url.clone(), s.admin.clone());
    let created: serde_json::Value = blocking(move || {
        ureq::post(&format!("{base}/api/users"))
            .header("Authorization", &format!("Bearer {admin_token}"))
            .send_json(
                serde_json::json!({"name": "Anna", "login": "anna", "password": "anna-pass-1"}),
            )
            .unwrap()
            .body_mut()
            .read_json()
            .unwrap()
    })
    .await;
    let_users_in(&s).await;
    let anna_enroll = created["install_url"]
        .as_str()
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_string();
    let anna_pc = helper_with(&s, anna_enroll, "farlink-e2e-shell-anna").await;
    let url = s.url.clone();
    let anna =
        blocking(move || farlink::net::Api::login(&url, "anna", "anna-pass-1").unwrap()).await;
    let mut person = open_view(&s, &format!("/ws/view/{anna_pc}?token={anna}")).await;
    let (out, done) = shell(&mut person, 1, "echo nope", Duration::from_millis(1500)).await;
    assert!(out.is_empty() && done.is_none(), "{done:?}");
}

/// The relay tells the helper whether the session may use the shell: only
/// the administrator's do (the helper's own check on the direct path rests on it).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_relay_allows_the_shell_only_in_the_administrators_sessions() {
    let s = start_server().await;
    let (mut agent, id, _secret) = fake_host(&s).await;
    let _admin = tokio::spawn(connect_async(
        s.ws(&format!("/ws/view/{id}?token={}", s.admin)),
    ));
    let AgentMsg::OpenSession { shell, .. } = next_json::<AgentMsg>(&mut agent).await else {
        panic!("expected open_session")
    };
    assert!(shell, "the administrator's session");

    let api = s.api();
    let id2 = id.clone();
    let link = blocking(move || api.create_grant(&id2, 30, false, "").unwrap()).await;
    let guest = farlink::net::parse_link(&link).unwrap();
    let _guest = tokio::spawn(connect_async(s.ws(&format!("/ws/guest/{}", guest.token))));
    let AgentMsg::OpenSession {
        shell, view_only, ..
    } = next_json::<AgentMsg>(&mut agent).await
    else {
        panic!("expected open_session")
    };
    assert!(!view_only);
    assert!(!shell, "a temporary link with control still gets no shell");

    // An account with the Administrator role gets it too; a user does not.
    for (login, role, want) in [("bro", "admin", true), ("anna", "user", false)] {
        let pw = format!("{login}-pass-1");
        let (code, made) = post_json(
            &s,
            "/api/users",
            &s.admin,
            serde_json::json!({"name": login, "login": login, "password": pw, "role": role}),
        )
        .await;
        assert_eq!(code, 200, "{made}");
        let uid = made["id"].as_str().unwrap();
        assert_eq!(
            post_json(
                &s,
                &format!("/api/users/{uid}/machines"),
                &s.admin,
                serde_json::json!({"machines": [id]})
            )
            .await
            .0,
            200
        );
        let_users_in(&s).await;
        let t = sign_in(&s, login, &pw).await;
        let _v = tokio::spawn(connect_async(s.ws(&format!("/ws/view/{id}?token={t}"))));
        let AgentMsg::OpenSession { shell, by, .. } = next_json::<AgentMsg>(&mut agent).await
        else {
            panic!("expected open_session")
        };
        assert_eq!(shell, want, "{login}");
        assert_eq!(
            matches!(by, farlink::proto::ConnectedBy::Admin { .. }),
            want,
            "{login}: {by:?}"
        );
    }

    // Older relays don't send the flag at all: no shell.
    let old: AgentMsg =
        serde_json::from_str(r#"{"t":"open_session","session_id":"x","view_only":false}"#).unwrap();
    assert!(matches!(old, AgentMsg::OpenSession { shell: false, .. }));
}

/// The relay tells the helper who opens each session, so the person at the
/// computer is told (`notice.rs`): the administrator, a temporary link by its
/// label, a person by name — but not the administrator's AI assistant.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_relay_tells_the_helper_who_connects() {
    use farlink::proto::ConnectedBy;
    let s = start_server().await;
    let (mut agent, id, _secret) = fake_host(&s).await;
    let next_by = async |agent: &mut Ws| {
        let AgentMsg::OpenSession { by, view_only, .. } = next_json::<AgentMsg>(agent).await else {
            panic!("expected open_session")
        };
        (by, view_only)
    };

    let _admin = tokio::spawn(connect_async(
        s.ws(&format!("/ws/view/{id}?token={}&view_only=1", s.admin)),
    ));
    assert_eq!(
        next_by(&mut agent).await,
        (
            ConnectedBy::Admin {
                assistant: false,
                name: String::new()
            },
            true
        ),
        "the built-in admin has no name to show"
    );
    let _mcp = tokio::spawn(connect_async(
        s.ws(&format!("/ws/view/{id}?token={}&client=mcp", s.admin)),
    ));
    let (mcp_by, mcp_view_only) = next_by(&mut agent).await;
    assert_eq!(
        (&mcp_by, mcp_view_only),
        (
            &ConnectedBy::Admin {
                assistant: true,
                name: String::new()
            },
            false
        )
    );
    // The helper shows no notice for the assistant (checks and background
    // commands shouldn't distract the person), but does for the administrator.
    let mut notices = farlink::notice::Notices::default();
    let now = std::time::Instant::now();
    assert!(
        notices.opened(&mcp_by, mcp_view_only, now).is_none(),
        "no notice for farlink mcp"
    );
    assert!(
        notices
            .opened(
                &ConnectedBy::Admin {
                    assistant: false,
                    name: String::new()
                },
                false,
                now
            )
            .is_some()
    );

    // An administrator account is named by its Name (users page), never by
    // its sign-in name; the same for its AI assistant.
    let (code, made) = post_json(
        &s,
        "/api/users",
        &s.admin,
        serde_json::json!({"name": "Bob Jones", "login": "bobj", "password": "bobj-pass-1", "role": "admin"}),
    )
    .await;
    assert_eq!(code, 200, "{made}");
    let bob = sign_in(&s, "bobj", "bobj-pass-1").await;
    let _bob = tokio::spawn(connect_async(s.ws(&format!("/ws/view/{id}?token={bob}"))));
    let (bob_by, _) = next_by(&mut agent).await;
    assert_eq!(
        bob_by,
        ConnectedBy::Admin {
            assistant: false,
            name: "Bob Jones".into()
        }
    );
    assert_eq!(
        farlink::notice::Notice::connected(&bob_by, false).title,
        "Bob Jones connected"
    );
    let _bob_mcp = tokio::spawn(connect_async(
        s.ws(&format!("/ws/view/{id}?token={bob}&client=mcp")),
    ));
    assert_eq!(
        next_by(&mut agent).await.0,
        ConnectedBy::Admin {
            assistant: true,
            name: "Bob Jones".into()
        }
    );

    for label in ["IT support", ""] {
        let api = s.api();
        let id2 = id.clone();
        let link = blocking(move || api.create_grant(&id2, 30, true, label).unwrap()).await;
        let guest = farlink::net::parse_link(&link).unwrap();
        let _guest = tokio::spawn(connect_async(s.ws(&format!("/ws/guest/{}", guest.token))));
        assert_eq!(
            next_by(&mut agent).await,
            (
                ConnectedBy::Link {
                    label: label.into()
                },
                true
            )
        );
    }

    // A person on their own computer.
    let (base, admin_token) = (s.url.clone(), s.admin.clone());
    let created: serde_json::Value = blocking(move || {
        ureq::post(&format!("{base}/api/users"))
            .header("Authorization", &format!("Bearer {admin_token}"))
            .send_json(
                serde_json::json!({"name": "Anna", "login": "anna", "password": "anna-pass-1"}),
            )
            .unwrap()
            .body_mut()
            .read_json()
            .unwrap()
    })
    .await;
    let_users_in(&s).await;
    let anna_enroll = created["install_url"]
        .as_str()
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_string();
    let (mut anna_agent, anna_pc, _) = fake_host_with(&s, &anna_enroll, "ANNA-PC").await;
    let url = s.url.clone();
    let anna =
        blocking(move || farlink::net::Api::login(&url, "anna", "anna-pass-1").unwrap()).await;
    let _person = tokio::spawn(connect_async(
        s.ws(&format!("/ws/view/{anna_pc}?token={anna}")),
    ));
    assert_eq!(
        next_by(&mut anna_agent).await,
        (
            ConnectedBy::Person {
                name: "Anna".into()
            },
            false
        )
    );

    // Older relays don't say: the helper still tells the person someone came.
    let old: AgentMsg =
        serde_json::from_str(r#"{"t":"open_session","session_id":"x","view_only":false}"#).unwrap();
    assert!(matches!(
        old,
        AgentMsg::OpenSession {
            by: ConnectedBy::Unknown,
            ..
        }
    ));
}

// ------------------------------------------------------------------ installation logs

/// GET with the given sign-in: (status, body bytes, content type).
fn get_as(url: &str, token: &str) -> (u16, Vec<u8>, String) {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into();
    let mut r = agent
        .get(url)
        .header("Authorization", &format!("Bearer {token}"))
        .call()
        .unwrap();
    let ct = r
        .headers()
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let body = r
        .body_mut()
        .with_config()
        .limit(64 << 20)
        .read_to_vec()
        .unwrap();
    (r.status().as_u16(), body, ct)
}

/// POST a log part like the install scripts do: the status code.
fn post_log(base: &str, token: &str, query: &str, text: &str) -> u16 {
    let agent: ureq::Agent = ureq::Agent::config_builder()
        .http_status_as_error(false)
        .build()
        .into();
    agent
        .post(&format!("{base}/install/{token}/log?{query}"))
        .header("Content-Type", "text/plain; charset=utf-8")
        .send(text.as_bytes())
        .unwrap()
        .status()
        .as_u16()
}

async fn install_logs(s: &TestServer) -> Vec<serde_json::Value> {
    let (base, admin) = (s.url.clone(), s.admin.clone());
    let (status, body, _) =
        blocking(move || get_as(&format!("{base}/api/install-logs"), &admin)).await;
    assert_eq!(status, 200);
    let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
    v["logs"].as_array().unwrap().clone()
}

async fn install_log_text(s: &TestServer, id: &str) -> String {
    let (base, admin, id) = (s.url.clone(), s.admin.clone(), id.to_string());
    let (status, body, ct) =
        blocking(move || get_as(&format!("{base}/api/install-logs/{id}"), &admin)).await;
    assert_eq!(status, 200);
    assert!(ct.starts_with("text/plain"), "{ct}");
    String::from_utf8(body).unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn installation_logs_are_kept_and_follow_the_new_computer() {
    let s = start_server().await;
    let token = s.relay.enroll_token();
    let id = "5b1f0c9e-7d3a-4f62-9a1e-1234567890ab";
    let (base, t) = (s.url.clone(), token.clone());
    blocking(move || {
        assert_eq!(
            post_log(
                &base,
                &t,
                &format!("id={id}&source=script&outcome=started&host=SRV2016"),
                "Install started by bob"
            ),
            204
        );
        // The helper's own part, sent the way `farlink-host install` sends it.
        farlink::install::send_install_log(
            &base,
            &t,
            id,
            "ok",
            &format!("[1/2] copy\n--token {t}\n[2/2] start service\n"),
        )
        .unwrap();
        assert_eq!(
            post_log(
                &base,
                &t,
                &format!("id={id}&source=script&outcome=ok&host=SRV2016"),
                "Done. This computer now appears in your Farlink list."
            ),
            204
        );
    })
    .await;

    // Shown before the helper ever connected: no computer record yet.
    let logs = install_logs(&s).await;
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0]["id"], id);
    assert_eq!(logs[0]["outcome"], "ok");
    assert_eq!(logs[0]["hostname"], "SRV2016");
    assert_eq!(logs[0]["sources"], serde_json::json!(["script", "host"]));
    assert!(logs[0]["machine_id"].is_null());
    assert!(
        logs[0]["os"].as_str().unwrap().len() > 1,
        "the host tells its system"
    );

    // The helper from that install enrols: the log belongs to it now.
    let (_agent, machine, secret) = fake_host_installed(&s, &token, "SRV2016", Some(id)).await;
    let logs = install_logs(&s).await;
    assert_eq!(logs[0]["machine_id"], machine.as_str());
    assert_eq!(logs[0]["machine_name"], "SRV2016");
    let text = install_log_text(&s, id).await;
    assert!(text.contains("Computer record: SRV2016"), "{text}");
    assert!(text.contains("Result:   installed"));
    let (a, b, c) = (
        text.find("Install started by bob").unwrap(),
        text.find("[2/2] start service").unwrap(),
        text.find("Done.").unwrap(),
    );
    assert!(a < b && b < c, "parts in the order they came: {text}");
    assert!(!text.contains(&token), "the install token is blanked out");
    assert!(text.contains("--token <install-token>"));

    // Renamed: the list follows the computer's record.
    let api = s.api();
    let m = machine.clone();
    blocking(move || api.rename(&m, "Front desk").unwrap()).await;
    assert_eq!(install_logs(&s).await[0]["machine_name"], "Front desk");

    // Reconnecting with its key never moves a log to it, even if it names one.
    let other = "77777777-0000-4000-8000-000000000000";
    let (base, t) = (s.url.clone(), token.clone());
    blocking(move || {
        assert_eq!(
            post_log(
                &base,
                &t,
                &format!("id={other}&source=script&outcome=failed"),
                "Could not download"
            ),
            204
        )
    })
    .await;
    let (mut ws, _) = connect_async(s.ws("/ws/agent")).await.unwrap();
    send(
        &mut ws,
        &AgentMsg::Register {
            enroll_token: None,
            machine_id: Some(machine.clone()),
            secret: Some(secret),
            hostname: "SRV2016".into(),
            os: "Windows Server 2016".into(),
            version: farlink::VERSION.into(),
            target: "x86_64-pc-windows-gnu".into(),
            monitors: vec![],
            install_id: Some(other.into()),
        },
    )
    .await;
    assert!(matches!(
        next_json::<AgentMsg>(&mut ws).await,
        AgentMsg::Registered { .. }
    ));
    let logs = install_logs(&s).await;
    assert_eq!(logs.len(), 2);
    let failed = logs.iter().find(|l| l["id"] == other).unwrap();
    assert!(failed["machine_id"].is_null());
    assert_eq!(failed["outcome"], "failed");

    // Download all: one ZIP with both logs and an index.
    let (base, admin) = (s.url.clone(), s.admin.clone());
    let (status, zip, ct) =
        blocking(move || get_as(&format!("{base}/api/install-logs.zip"), &admin)).await;
    assert_eq!(status, 200);
    assert_eq!(ct, "application/zip");
    assert!(zip.starts_with(b"PK\x03\x04"));
    let has = |name: &[u8]| zip.windows(name.len()).any(|w| w == name);
    assert!(has(b"index.csv"));
    assert!(has(b"Could not download"));
    assert!(has(b"Computer record: Front desk"));
    assert!(has(b"-SRV2016-5b1f0c9e.txt"));
    assert_eq!(
        &zip[zip.len() - 22..zip.len() - 18],
        b"PK\x05\x06",
        "ends with the ZIP directory"
    );

    // The page itself.
    let base = s.url.clone();
    let (status, page, _) = blocking(move || get_as(&format!("{base}/logs"), "")).await;
    assert_eq!(status, 200);
    assert!(String::from_utf8_lossy(&page).contains("/assets/logs.js"));

    // Files on disk, owner only.
    let dir = s.relay.cfg.data_dir.join("install-logs");
    assert!(dir.join(format!("{id}.log")).is_file());
    assert!(dir.join(format!("{id}.json")).is_file());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn installation_logs_are_for_the_administrator_only() {
    let s = start_server().await;
    let (base, admin) = (s.url.clone(), s.admin.clone());
    let created: serde_json::Value = blocking(move || {
        ureq::post(&format!("{base}/api/users"))
            .header("Authorization", &format!("Bearer {admin}"))
            .send_json(
                serde_json::json!({"name": "Anna", "login": "anna", "password": "anna-pass-1"}),
            )
            .unwrap()
            .body_mut()
            .read_json()
            .unwrap()
    })
    .await;
    let_users_in(&s).await;
    let anna_link = created["install_url"]
        .as_str()
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_string();
    let id = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
    let (base, link, general) = (s.url.clone(), anna_link.clone(), s.relay.enroll_token());
    blocking(move || {
        // Only with a valid install link and a sane id.
        assert_eq!(
            post_log(&base, "not-a-link", &format!("id={id}&outcome=ok"), "x"),
            404
        );
        assert_eq!(
            post_log(&base, &general, "id=../../state&outcome=ok", "x"),
            400
        );
        assert_eq!(post_log(&base, &general, "outcome=ok", "x"), 400);
        // A person's install link: the log says whose it was.
        assert_eq!(
            post_log(
                &base,
                &link,
                &format!("id={id}&source=script&outcome=started&host=ANNA-PC"),
                "Install started"
            ),
            204
        );
    })
    .await;
    let logs = install_logs(&s).await;
    assert_eq!(logs.len(), 1, "refused uploads leave nothing behind");
    assert_eq!(logs[0]["person"], "Anna");
    assert!(install_log_text(&s, id).await.contains("Link of:  Anna"));

    let base = s.url.clone();
    let anna =
        blocking(move || farlink::net::Api::login(&base, "anna", "anna-pass-1").unwrap()).await;
    let base = s.url.clone();
    blocking(move || {
        for path in [
            "/api/install-logs",
            "/api/install-logs.zip",
            &format!("/api/install-logs/{id}"),
        ] {
            assert_eq!(
                get_as(&format!("{base}{path}"), "").0,
                401,
                "{path} without sign-in"
            );
            assert_eq!(
                get_as(&format!("{base}{path}"), &anna).0,
                401,
                "{path} for a person"
            );
        }
    })
    .await;
    let (base, admin) = (s.url.clone(), s.admin.clone());
    let missing = blocking(move || {
        get_as(
            &format!("{base}/api/install-logs/00000000-0000-0000-0000-000000000000"),
            &admin,
        )
        .0
    })
    .await;
    assert_eq!(missing, 404);
}

/// The real Linux install script, run here against the test relay with a
/// stand-in helper (and a `sudo` that just runs the command).
#[cfg(unix)]
async fn run_linux_script(s: &TestServer, helper_exit: i32) -> (i32, String) {
    run_linux_script_with(
        s,
        &format!(
            "echo \"stand-in host: $*\"\necho 'something went wrong' >&2\nexit {helper_exit}\n"
        ),
        None,
    )
    .await
}

/// The real Linux install script with a stand-in host (`host` = its shell
/// body), stopped after `limit` when given (exit code then -1).
#[cfg(unix)]
async fn run_linux_script_with(
    s: &TestServer,
    host: &str,
    limit: Option<std::time::Duration>,
) -> (i32, String) {
    use std::os::unix::fs::PermissionsExt;
    let dir = farlink::util::unique_temp_dir("farlink-script");
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let sudo = bin.join("sudo");
    std::fs::write(&sudo, "#!/bin/sh\nexec \"$@\"\n").unwrap();
    std::fs::set_permissions(&sudo, std::fs::Permissions::from_mode(0o755)).unwrap();
    for target in ["x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"] {
        let rel = s.relay.cfg.releases_dir.join(target);
        std::fs::create_dir_all(&rel).unwrap();
        std::fs::write(rel.join("farlink-host"), format!("#!/bin/sh\n{host}")).unwrap();
    }
    let token = s.relay.enroll_token();
    let base = s.url.clone();
    let t = token.clone();
    let script = blocking(move || {
        ureq::get(&format!("{base}/install/{t}/linux.sh"))
            .call()
            .unwrap()
            .body_mut()
            .read_to_string()
            .unwrap()
    })
    .await;
    let path = dir.join("linux.sh");
    std::fs::write(&path, script).unwrap();
    let out = tokio::process::Command::new("sh")
        .arg(&path)
        .env(
            "PATH",
            format!(
                "{}:{}",
                bin.display(),
                std::env::var("PATH").unwrap_or_default()
            ),
        )
        .env_remove("SUDO_USER")
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .output();
    let out = match limit {
        Some(limit) => match tokio::time::timeout(limit, out).await {
            Ok(out) => out.unwrap(),
            Err(_) => {
                let _ = std::fs::remove_dir_all(dir);
                return (-1, String::new());
            }
        },
        None => out.await.unwrap(),
    };
    let shown =
        String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
    let _ = std::fs::remove_dir_all(dir);
    (out.status.code().unwrap_or(-1), shown)
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn linux_install_script_sends_what_it_showed() {
    let s = start_server().await;
    let token = s.relay.enroll_token();

    let (code, shown) = run_linux_script(&s, 0).await;
    assert_eq!(code, 0, "{shown}");
    assert!(shown.contains("Done."), "{shown}");
    let logs = install_logs(&s).await;
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0]["outcome"], "ok");
    assert_eq!(logs[0]["sources"], serde_json::json!(["script"]));
    let id = logs[0]["id"].as_str().unwrap().to_string();
    let text = install_log_text(&s, &id).await;
    assert!(text.contains("Install started on"), "{text}");
    assert!(text.contains("Downloading the Farlink host..."), "{text}");
    // Milestones also went out live, each with the time it arrived.
    for live in [
        " script Downloading the Farlink host...",
        " script Starting the host installer (its steps follow)...",
        " script Host installer finished after ",
    ] {
        assert!(text.contains(live), "live line {live:?}: {text}");
    }
    assert!(text.contains(" MB in "), "download size and time: {text}");
    assert!(text.contains("stand-in host: install --server"), "{text}");
    assert!(
        text.contains(&format!("--install-id {id}")),
        "the host is told the same id: {text}"
    );
    assert!(
        text.contains("something went wrong"),
        "errors are in it too: {text}"
    );
    assert!(text.contains("Done."));
    assert!(!text.contains(&token), "token blanked: {text}");

    // The helper installer fails: so does the script, and the log says so.
    let (code, shown) = run_linux_script(&s, 3).await;
    assert_ne!(code, 0, "{shown}");
    assert!(shown.contains("Install failed"), "{shown}");
    let logs = install_logs(&s).await;
    assert_eq!(logs.len(), 2);
    let failed = logs.iter().find(|l| l["id"] != id.as_str()).unwrap();
    assert_eq!(failed["outcome"], "failed");
    let text = install_log_text(&s, failed["id"].as_str().unwrap()).await;
    assert!(
        text.contains("Install failed: the host installer stopped with an error"),
        "{text}"
    );
    assert!(!text.contains("Done."), "{text}");
}

/// The install never finishes (here the host installer hangs; on a real PC
/// it was a hung `netsh`, then a restart): the relay's log still shows how
/// far it got, since the script sends each milestone as it happens.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_install_that_never_finishes_still_shows_how_far_it_got() {
    let s = start_server().await;
    let (code, _) = run_linux_script_with(
        &s,
        "echo 'stand-in host hangs'\nsleep 20\n",
        Some(std::time::Duration::from_secs(4)),
    )
    .await;
    assert_eq!(code, -1, "stopped while hanging");
    let logs = install_logs(&s).await;
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0]["outcome"], "started", "never finished");
    let text = install_log_text(&s, logs[0]["id"].as_str().unwrap()).await;
    assert!(text.contains(" MB in "), "{text}");
    assert!(
        text.contains(" script Starting the host installer (its steps follow)..."),
        "{text}"
    );
    assert!(!text.contains("Host installer finished"), "{text}");
}

/// The real `farlink-host install`, failing before it changes anything
/// (unknown desktop user): the error reaches the relay's log.
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn helper_installer_sends_its_error() {
    let s = start_server().await;
    let token = s.relay.enroll_token();
    let id = "c0ffee00-1234-4abc-8def-000000000001";
    let out = tokio::process::Command::new(env!("CARGO_BIN_EXE_farlink-host"))
        .args([
            "install",
            "--server",
            &s.url,
            "--token",
            &token,
            "--user",
            "no-such-user-farlink-test",
            "--install-id",
            id,
        ])
        .output()
        .await
        .unwrap();
    assert!(!out.status.success());
    let logs = install_logs(&s).await;
    assert_eq!(logs.len(), 1);
    assert_eq!(logs[0]["id"], id);
    assert_eq!(logs[0]["outcome"], "failed");
    assert_eq!(logs[0]["sources"], serde_json::json!(["host"]));
    assert_eq!(logs[0]["hostname"], farlink::util::hostname().as_str());
    let text = install_log_text(&s, id).await;
    assert!(
        text.contains(&format!("Farlink host {} installer", farlink::VERSION)),
        "{text}"
    );
    assert!(text.contains("--user no-such-user-farlink-test"), "{text}");
    // Its lines went out live (time + source before each) and the last
    // part only adds the result, so nothing is in the log twice.
    assert!(
        text.lines().any(
            |l| l.ends_with("error: user 'no-such-user-farlink-test' not found")
                && l.contains(" host ")
        ),
        "{text}"
    );
    assert!(text.contains("Host installer FAILED after "), "{text}");
    assert_eq!(text.matches("not found").count(), 1, "{text}");
    assert!(
        text.contains("error: user 'no-such-user-farlink-test' not found"),
        "{text}"
    );
    assert!(!text.contains(&token), "{text}");
}

/// Plays into memory (instead of this computer's speakers).
struct Recorder(std::sync::Arc<std::sync::Mutex<Vec<i16>>>);

impl farlink::audio::Sink for Recorder {
    fn play(&mut self, pcm: &[i16]) -> anyhow::Result<()> {
        self.0.lock().unwrap().extend_from_slice(pcm);
        Ok(())
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_helper_sends_its_sound_only_while_the_viewer_listens() {
    use farlink::net::{ConnState, SessionHandle, Target};
    use std::sync::{Arc, Mutex};
    let s = start_server().await;
    let machine = real_helper(&s).await;
    // Watching only: hearing is part of watching.
    let target = Target::Admin {
        server: s.url.clone(),
        token: s.admin.clone(),
        machine_id: machine,
        view_only: true,
        mcp: false,
    };
    let q = farlink::quality::Quality::preset(farlink::quality::Preset::Fast);
    let h = SessionHandle::start(target, q, true, Arc::new(|| {}));
    let played = Arc::new(Mutex::new(Vec::<i16>::new()));
    let p2 = played.clone();
    h.set_sound_output(Arc::new(move || {
        Ok(Box::new(Recorder(p2.clone())) as Box<dyn farlink::audio::Sink>)
    }));
    wait_for(&h, "session live", |sh| sh.state == ConnState::Live).await;
    assert!(
        h.shared.lock().unwrap().helper_audio,
        "the host says it can send sound"
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        h.shared.lock().unwrap().sound_packets,
        0,
        "nothing recorded until asked"
    );

    // Listening: the demo computer's chime arrives and is played.
    h.set_sound(true);
    wait_for(&h, "sound", |sh| sh.sound_packets >= 10).await;
    for _ in 0..100 {
        if played
            .lock()
            .unwrap()
            .iter()
            .any(|s| s.unsigned_abs() > 1000)
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        played
            .lock()
            .unwrap()
            .iter()
            .any(|s| s.unsigned_abs() > 1000),
        "the chime was played"
    );

    // Muted: the helper stops recording (over a whole chime period).
    h.set_sound(false);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let n = h.shared.lock().unwrap().sound_packets;
    tokio::time::sleep(Duration::from_millis(3500)).await;
    assert_eq!(
        h.shared.lock().unwrap().sound_packets,
        n,
        "no sound after muting"
    );

    // And back.
    h.set_sound(true);
    wait_for(&h, "sound again", |sh| sh.sound_packets >= n + 5).await;
}

/// Before an update replaces a program, the old version starts the new one
/// with `version` and expects exactly its version back (update::starts_and_answers).
#[test]
fn every_program_answers_the_update_try_run() {
    for exe in [
        env!("CARGO_BIN_EXE_farlink-host"),
        env!("CARGO_BIN_EXE_farlink"),
        env!("CARGO_BIN_EXE_farlink-server"),
    ] {
        farlink::update::starts_and_answers(std::path::Path::new(exe), farlink::VERSION)
            .unwrap_or_else(|e| panic!("{exe}: {e:#}"));
    }
}

/// POST with a JSON body as `token`: (status, answer).
async fn post_json(
    s: &TestServer,
    path: &str,
    token: &str,
    body: serde_json::Value,
) -> (u16, serde_json::Value) {
    let (url, token) = (format!("{}{path}", s.url), token.to_string());
    blocking(move || {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .into();
        let mut r = agent
            .post(&url)
            .header("Authorization", &format!("Bearer {token}"))
            .send_json(body)
            .unwrap();
        (
            r.status().as_u16(),
            r.body_mut().read_json().unwrap_or_default(),
        )
    })
    .await
}

/// Waits until `check` holds for the overview (the relay handles agent
/// messages on its own time).
async fn overview_until(s: &TestServer, what: &str, check: impl Fn(&Overview) -> bool) -> Overview {
    for _ in 0..100 {
        let o = s.overview().await;
        if check(&o) {
            return o;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    panic!("never happened: {what}");
}

/// No message from the relay for a moment (only pictures-free JSON counts).
async fn quiet(ws: &mut Ws) {
    if let Ok(Some(Ok(Message::Text(t)))) =
        tokio::time::timeout(Duration::from_millis(300), ws.next()).await
    {
        panic!("unexpected message: {t}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn locate_icon_follows_the_admin_and_a_click_highlights_that_computer() {
    let s = start_server().await;
    // Off at first: fake_host checks the relay said so right after registering.
    let (mut front, front_id, _) = fake_host_with(&s, &s.relay.enroll_token(), "FRONTDESK").await;
    let (mut back, back_id, _) = fake_host_with(&s, &s.relay.enroll_token(), "BACKOFFICE").await;
    let located = |o: &Overview, id: &str| {
        o.machines
            .iter()
            .find(|m| m.machine.id == id)
            .unwrap()
            .located
    };
    let o = s.overview().await;
    assert!(!o.locate);

    // A click while Locate is off (an old icon) highlights nothing.
    send(&mut front, &AgentMsg::Located).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(located(&s.overview().await, &front_id), None);

    // Only the administrator switches it.
    assert_eq!(
        post_json(
            &s,
            "/api/locate",
            "not-a-session",
            serde_json::json!({"on": true})
        )
        .await
        .0,
        401
    );
    let (base, admin) = (s.url.clone(), s.admin.clone());
    let created: serde_json::Value = blocking(move || {
        ureq::post(&format!("{base}/api/users"))
            .header("Authorization", &format!("Bearer {admin}"))
            .send_json(
                serde_json::json!({"name": "Olga", "login": "olga", "password": "olga-pass-1"}),
            )
            .unwrap()
            .body_mut()
            .read_json()
            .unwrap()
    })
    .await;
    assert!(created["install_url"].is_string());
    let url = s.url.clone();
    let olga =
        blocking(move || farlink::net::Api::login(&url, "olga", "olga-pass-1").unwrap()).await;
    assert_eq!(
        post_json(&s, "/api/locate", &olga, serde_json::json!({"on": true}))
            .await
            .0,
        401
    );
    quiet(&mut front).await;

    // On: every connected helper is told to show the icon.
    let api = s.api();
    blocking(move || api.set_locate(true).unwrap()).await;
    for ws in [&mut front, &mut back] {
        assert!(matches!(
            next_json::<AgentMsg>(ws).await,
            AgentMsg::Locate { on: true }
        ));
    }
    assert!(s.overview().await.locate);
    // A person never sees the switch.
    let api = farlink::net::Api {
        server: s.url.clone(),
        token: olga.clone(),
    };
    assert!(!blocking(move || api.overview().unwrap()).await.locate);
    // A helper connecting later is told too (fake_host checks it gets "on").
    let (_late, _, _) = fake_host_with(&s, &s.relay.enroll_token(), "LATECOMER").await;

    // Someone at the front desk clicks it: only that computer is highlighted.
    send(&mut front, &AgentMsg::Located).await;
    let o = overview_until(&s, "front desk highlighted", |o| {
        located(o, &front_id).is_some()
    })
    .await;
    assert!(located(&o, &front_id).unwrap() < farlink::proto::LOCATE_SHOWN_SECS);
    assert_eq!(located(&o, &back_id), None);
    // It goes out to the apps as a plain number of seconds.
    let raw = serde_json::to_value(
        o.machines
            .iter()
            .find(|m| m.machine.id == front_id)
            .unwrap(),
    )
    .unwrap();
    assert!(raw["located"].is_u64(), "{raw}");
    let raw =
        serde_json::to_value(o.machines.iter().find(|m| m.machine.id == back_id).unwrap()).unwrap();
    assert!(
        raw.get("located").is_none(),
        "left out when not located: {raw}"
    );

    // Off: the icons go away and so does the highlight.
    let api = s.api();
    blocking(move || api.set_locate(false).unwrap()).await;
    for ws in [&mut front, &mut back] {
        assert!(matches!(
            next_json::<AgentMsg>(ws).await,
            AgentMsg::Locate { on: false }
        ));
    }
    let o = s.overview().await;
    assert!(!o.locate);
    assert_eq!(located(&o, &front_id), None);
    assert!(!s.relay.locate_on());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failed_helper_updates_are_logged_on_the_relay() {
    let s = start_server().await;
    let (mut agent, id, secret) = fake_host(&s).await;
    let log_id = farlink::server::update_log_id(&id, "99.0.0");
    let read_log = |s: &TestServer, log_id: &str| {
        let (base, admin) = (s.url.clone(), s.admin.clone());
        let path = format!("{base}/api/install-logs/{log_id}");
        blocking(move || {
            let (status, body, _) = get_as(&path, &admin);
            assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
            String::from_utf8(body).unwrap()
        })
    };

    // A helper that tells the whole story.
    send(
        &mut agent,
        &AgentMsg::UpdateFailed {
            version: "99.0.0".into(),
            error: "version 99.0.0 can't run on this computer".into(),
            log: "Update of farlink-host failed\nerror:\n  it stopped at once (exit code: 0xc0000135): a DLL it needs is missing\n".into(),
        },
    )
    .await;
    let mut logs = Vec::new();
    for _ in 0..100 {
        logs = install_logs(&s).await;
        if !logs.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let l = logs
        .iter()
        .find(|l| l["id"] == log_id.as_str())
        .expect("update log listed");
    assert_eq!(
        l["machine_id"],
        id.as_str(),
        "belongs to the computer: /logs#machine=<id> shows it"
    );
    assert_eq!(l["outcome"], "failed");
    assert_eq!(l["sources"], serde_json::json!(["update"]));
    assert_eq!(l["hostname"], "SRV2016");
    let text = read_log(&s, &log_id).await;
    assert!(text.starts_with("Farlink update log"), "{text}");
    assert!(text.contains("Result:   update failed"), "{text}");
    assert!(
        text.contains("· update · failed") && text.contains("a DLL it needs is missing"),
        "{text}"
    );
    // The list still shows the short reason.
    let o = s.overview().await;
    let m = o.machines.iter().find(|m| m.machine.id == id).unwrap();
    assert_eq!(
        m.update_error.as_deref(),
        Some("version 99.0.0 can't run on this computer")
    );

    // An older helper sends only the reason: logged as that, into the same log.
    send(&mut agent, &serde_json::json!({"t": "update_failed", "version": "99.0.0", "error": "checksum mismatch"})).await;
    let mut text = String::new();
    for _ in 0..100 {
        text = read_log(&s, &log_id).await;
        if text.contains("checksum mismatch") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(
        text.contains("sends no details") && text.contains("checksum mismatch"),
        "{text}"
    );
    assert_eq!(
        text.matches("· update · failed").count(),
        2,
        "both tries in one log: {text}"
    );
    assert_eq!(install_logs(&s).await.len(), 1);

    // It works in the end: the helper is back with 99.0.0 and the log says so.
    drop(agent);
    let (mut ws, _) = connect_async(s.ws("/ws/agent")).await.unwrap();
    send(
        &mut ws,
        &AgentMsg::Register {
            enroll_token: None,
            machine_id: Some(id.clone()),
            secret: Some(secret),
            hostname: "SRV2016".into(),
            os: "Windows Server 2016".into(),
            version: "99.0.0".into(),
            target: "x86_64-pc-windows-gnu".into(),
            monitors: vec![],
            install_id: None,
        },
    )
    .await;
    assert!(matches!(
        next_json::<AgentMsg>(&mut ws).await,
        AgentMsg::Registered { .. }
    ));
    let mut text = String::new();
    for _ in 0..100 {
        text = read_log(&s, &log_id).await;
        if text.contains("Result:   updated") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(text.contains("Result:   updated"), "{text}");
    assert!(
        text.contains(&format!("Now running 99.0.0 (was {})", farlink::VERSION)),
        "{text}"
    );
    assert_eq!(install_logs(&s).await[0]["outcome"], "ok");
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_real_helper_reports_why_its_update_failed() {
    let s = start_server().await;
    // Published: a "new version" that can't start here.
    let rel = s
        .relay
        .cfg
        .releases_dir
        .join(farlink::util::current_target());
    std::fs::create_dir_all(&rel).unwrap();
    std::fs::write(
        rel.join("farlink-host"),
        "#!/bin/sh\necho 'error while loading shared libraries: libfoo.so.1' >&2\nexit 127\n",
    )
    .unwrap();
    std::fs::write(s.relay.cfg.releases_dir.join("version.txt"), "99.0.0\n").unwrap();

    let e = farlink::host::run_update(&s.url, true)
        .await
        .expect_err("must fail");
    assert_eq!(e.version.as_deref(), Some("99.0.0"));
    assert!(
        e.error.contains("can't run on this computer"),
        "{}",
        e.error
    );
    for want in [
        "Update of farlink-host failed",
        &format!("running:   {}", farlink::VERSION),
        "wanted:    99.0.0",
        "the administrator (Update)",
        "caused by: it stopped at once",
        "libfoo.so.1",
        "files in ",
    ] {
        assert!(e.log.contains(want), "{want:?} missing from:\n{}", e.log);
    }
    // The test program itself was left alone, and nothing is left next to it.
    let exe = std::env::current_exe().unwrap();
    let staged = exe.with_file_name(format!(
        "{}.new",
        exe.file_name().unwrap().to_string_lossy()
    ));
    assert!(!staged.exists());

    // Nothing newer and not forced: no update, no error.
    std::fs::write(
        s.relay.cfg.releases_dir.join("version.txt"),
        format!("{}\n", farlink::VERSION),
    )
    .unwrap();
    assert!(matches!(
        farlink::host::run_update(&s.url, false).await,
        Ok(None)
    ));
}

/// A heartbeat telling the relay about one network card.
async fn heartbeat_with_card(ws: &mut Ws, mac: Option<&str>, net: &str) {
    let ip = net.split('/').next().unwrap();
    let stats = farlink::sysstat::SystemStats {
        ifaces: vec![farlink::sysstat::NetIface {
            name: "Ethernet".into(),
            addrs: vec![ip.into()],
            mac: mac.map(str::to_string),
            nets: vec![net.into()],
        }],
        ..Default::default()
    };
    send(
        ws,
        &AgentMsg::Heartbeat {
            monitors: farlink::desktop::TestPattern::dual().monitors,
            stats: Some(stats),
        },
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sleeping_computers_are_woken_by_a_neighbour_in_their_network() {
    let s = start_server().await;
    let (mut desk, desk_id, desk_secret) =
        fake_host_with(&s, &s.relay.enroll_token(), "DESK").await;
    let (mut srv, _, _) = fake_host_with(&s, &s.relay.enroll_token(), "SRV").await;
    let (mut far, _, _) = fake_host_with(&s, &s.relay.enroll_token(), "FAR").await;
    let (mut old, old_id, _) = fake_host_with(&s, &s.relay.enroll_token(), "OLD").await;
    heartbeat_with_card(&mut desk, Some("AA:BB:CC:DD:EE:01"), "192.168.1.20/24").await;
    heartbeat_with_card(&mut srv, Some("aa:bb:cc:dd:ee:02"), "192.168.1.5/24").await;
    heartbeat_with_card(&mut far, Some("aa:bb:cc:dd:ee:03"), "10.9.0.5/24").await;
    // An older helper reports no card: it can't be woken, nor wake others.
    send(
        &mut old,
        &AgentMsg::Heartbeat {
            monitors: vec![],
            stats: Some(Default::default()),
        },
    )
    .await;
    overview_until(&s, "cards known", |o| {
        o.machines
            .iter()
            .filter(|m| m.stats.as_ref().is_some_and(|s| !s.ifaces.is_empty()))
            .count()
            == 3
    })
    .await;
    // Online computers are not woken.
    assert!(!view(&s.overview().await, &desk_id).can_wake);
    let (code, body) = post_json(
        &s,
        &format!("/api/machines/{desk_id}/wake"),
        &s.admin,
        serde_json::json!({}),
    )
    .await;
    assert_eq!(code, 400);
    assert!(
        body["error"].as_str().unwrap().contains("already online"),
        "{body}"
    );

    // The desk goes to sleep: its card is remembered.
    desk.close(None).await.unwrap();
    drop(desk);
    drop(old);
    let o = overview_until(&s, "desk offline", |o| {
        !view(o, &desk_id).online && !view(o, &old_id).online
    })
    .await;
    assert!(view(&o, &desk_id).can_wake);
    assert!(!view(&o, &desk_id).waking);
    assert!(!view(&o, &old_id).can_wake, "no card known");
    let (code, body) = post_json(
        &s,
        &format!("/api/machines/{old_id}/wake"),
        &s.admin,
        serde_json::json!({}),
    )
    .await;
    assert_eq!(code, 400);
    assert!(
        body["error"].as_str().unwrap().contains("network card"),
        "{body}"
    );

    // Only signed-in people: no sign-in, or a person it doesn't belong to, can't.
    let path = format!("/api/machines/{desk_id}/wake");
    assert_eq!(
        post_json(&s, &path, "not-a-session", serde_json::json!({}))
            .await
            .0,
        401
    );
    let (base, admin) = (s.url.clone(), s.admin.clone());
    let anna_user: serde_json::Value = blocking(move || {
        ureq::post(&format!("{base}/api/users"))
            .header("Authorization", &format!("Bearer {admin}"))
            .send_json(
                serde_json::json!({"name": "Anna", "login": "anna", "password": "anna-pass-1"}),
            )
            .unwrap()
            .body_mut()
            .read_json()
            .unwrap()
    })
    .await;
    let_users_in(&s).await;
    let anna = mine_token(&s).await;
    assert_eq!(
        post_json(&s, &path, &anna, serde_json::json!({})).await.0,
        403
    );
    quiet(&mut srv).await;
    quiet(&mut far).await;

    // The administrator wakes it: only the neighbour in the same network sends
    // (the one elsewhere behind the same router is not needed).
    let api = s.api();
    let id = desk_id.clone();
    let via = blocking(move || api.wake(&id).unwrap()).await;
    assert_eq!(via, ["SRV"]);
    match next_json::<AgentMsg>(&mut srv).await {
        AgentMsg::Wake { macs, to } => {
            assert_eq!(macs, ["aa:bb:cc:dd:ee:01"]);
            assert_eq!(to, ["192.168.1.255"]);
        }
        other => panic!("expected wake: {other:?}"),
    }
    quiet(&mut far).await;
    assert!(view(&s.overview().await, &desk_id).waking);

    // Once it is Anna's, she may wake it too. With the server gone, the
    // computer behind the same router (same public address) is asked instead.
    let anna_id = anna_user["id"].as_str().unwrap().to_string();
    assert_eq!(
        post_json(
            &s,
            &format!("/api/machines/{desk_id}/users"),
            &s.admin,
            serde_json::json!({"users": [anna_id]})
        )
        .await
        .0,
        200
    );
    srv.close(None).await.unwrap();
    drop(srv);
    overview_until(&s, "server offline", |o| {
        o.machines.iter().filter(|m| m.online).count() == 1
    })
    .await;
    let (code, body) = post_json(&s, &path, &anna, serde_json::json!({})).await;
    assert_eq!(code, 200, "{body}");
    assert_eq!(body["via"], serde_json::json!(["FAR"]));
    assert!(matches!(
        next_json::<AgentMsg>(&mut far).await,
        AgentMsg::Wake { .. }
    ));

    // It wakes up: no longer "waking"; its card stays saved with the computer.
    let (mut back, _) = connect_async(s.ws("/ws/agent")).await.unwrap();
    send(
        &mut back,
        &AgentMsg::Register {
            enroll_token: None,
            machine_id: Some(desk_id.clone()),
            secret: Some(desk_secret),
            hostname: "DESK".into(),
            os: "Windows Server 2016".into(),
            version: farlink::VERSION.into(),
            target: "x86_64-pc-windows-gnu".into(),
            monitors: farlink::desktop::TestPattern::dual().monitors,
            install_id: None,
        },
    )
    .await;
    assert!(matches!(
        next_json::<AgentMsg>(&mut back).await,
        AgentMsg::Registered { .. }
    ));
    let o = overview_until(&s, "desk back", |o| view(o, &desk_id).online).await;
    assert!(!view(&o, &desk_id).waking && !view(&o, &desk_id).can_wake);
    let saved = std::fs::read_to_string(s._dir.join("state.json")).unwrap();
    assert!(
        saved.contains("aa:bb:cc:dd:ee:01") && saved.contains("192.168.1.20/24"),
        "saved with the computer"
    );
}

fn view(o: &Overview, id: &str) -> farlink::server::MachineView {
    o.machines
        .iter()
        .find(|m| m.machine.id == id)
        .unwrap()
        .clone()
}

/// A helper whose connection goes quiet without closing (a computer that fell
/// asleep, lost power or its cable) is offline after a few unanswered pings;
/// one that answers stays online even without heartbeats.
#[tokio::test]
async fn silent_helper_counts_as_offline() {
    let s = start_server_with(|c| c.agent_ping = Some(Duration::from_millis(150))).await;
    let (quiet_ws, quiet_id, _) = fake_host_with(&s, &s.relay.enroll_token(), "QUIET").await;
    let (mut alive, alive_id, _) = fake_host_with(&s, &s.relay.enroll_token(), "ALIVE").await;
    // Reading is what answers the relay's pings (the WebSocket library does it).
    let reader = tokio::spawn(async move { while let Some(Ok(_)) = alive.next().await {} });
    let o = overview_until(&s, "the quiet one offline", |o| !view(o, &quiet_id).online).await;
    assert!(
        !view(&o, &quiet_id).asleep,
        "it never said it was going to sleep"
    );
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(
        view(&s.overview().await, &alive_id).online,
        "answering pings keeps it online"
    );
    reader.abort();
    drop(quiet_ws);
}

/// "Going to sleep" from the helper: offline at once and shown as asleep,
/// until it registers again.
#[tokio::test]
async fn helper_going_to_sleep_shows_as_asleep() {
    let s = start_server().await;
    let (mut ws, id, secret) = fake_host(&s).await;
    send(&mut ws, &AgentMsg::Sleeping).await;
    let o = overview_until(&s, "asleep", |o| !view(o, &id).online).await;
    assert!(view(&o, &id).asleep);
    let (mut back, _) = connect_async(s.ws("/ws/agent")).await.unwrap();
    send(
        &mut back,
        &AgentMsg::Register {
            enroll_token: None,
            machine_id: Some(id.clone()),
            secret: Some(secret),
            hostname: "SRV2016".into(),
            os: "Windows Server 2016".into(),
            version: farlink::VERSION.into(),
            target: "x86_64-pc-windows-gnu".into(),
            monitors: farlink::desktop::TestPattern::dual().monitors,
            install_id: None,
        },
    )
    .await;
    assert!(matches!(
        next_json::<AgentMsg>(&mut back).await,
        AgentMsg::Registered { .. }
    ));
    let o = overview_until(&s, "awake", |o| view(o, &id).online).await;
    assert!(!view(&o, &id).asleep);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn activity_reaches_the_admin_only_while_the_helper_is_connected() {
    use farlink::activity::Activity;
    let s = start_server().await;
    let (base, admin) = (s.url.clone(), s.admin.clone());
    let created: serde_json::Value = blocking(move || {
        ureq::post(&format!("{base}/api/users"))
            .header("Authorization", &format!("Bearer {admin}"))
            .send_json(
                serde_json::json!({"name": "Anna", "login": "anna", "password": "anna-pass-1"}),
            )
            .unwrap()
            .body_mut()
            .read_json()
            .unwrap()
    })
    .await;
    let_users_in(&s).await;
    let anna_token = created["install_url"]
        .as_str()
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_string();
    let (mut busy, busy_id, _) = fake_host_with(&s, &anna_token, "BUSY-PC").await;
    let (mut quiet_pc, quiet_id, _) = fake_host_with(&s, &s.relay.enroll_token(), "QUIET-PC").await;
    let activity = |o: &Overview, id: &str| {
        o.machines
            .iter()
            .find(|m| m.machine.id == id)
            .unwrap()
            .activity
    };

    // Nothing known before the first message (older helpers never send one),
    // and then it is left out of the JSON.
    let o = s.overview().await;
    assert_eq!(activity(&o, &busy_id), None);
    let raw = serde_json::to_value(&o.machines[0]).unwrap();
    assert!(raw.get("activity").is_none(), "{raw}");

    // Each helper says how busy its person is; the latest one counts.
    send(
        &mut quiet_pc,
        &AgentMsg::Activity {
            mouse: 0.0,
            keys: 0,
        },
    )
    .await;
    send(
        &mut busy,
        &AgentMsg::Activity {
            mouse: 3.0,
            keys: 10,
        },
    )
    .await;
    send(
        &mut busy,
        &AgentMsg::Activity {
            mouse: 12.5,
            keys: 300,
        },
    )
    .await;
    let o = overview_until(&s, "both activities", |o| {
        activity(o, &busy_id)
            == Some(Activity {
                mouse: 12.5,
                keys: 300,
            })
            && activity(o, &quiet_id).is_some()
    })
    .await;
    assert_eq!(
        activity(&o, &quiet_id),
        Some(Activity::default()),
        "online, nobody at it: black"
    );
    assert!(activity(&o, &busy_id).unwrap().score() > activity(&o, &quiet_id).unwrap().score());

    // Anna sees her computer but not how busy it is: that is the administrator's.
    let api = farlink::net::Api {
        server: s.url.clone(),
        token: mine_token(&s).await,
    };
    let theirs = blocking(move || api.overview().unwrap()).await;
    assert_eq!(theirs.machines.len(), 1);
    assert_eq!(theirs.machines[0].activity, None);

    // Offline: forgotten (the relay keeps it in memory, per connection).
    drop(busy);
    let o = overview_until(&s, "busy offline", |o| {
        !o.machines
            .iter()
            .find(|m| m.machine.id == busy_id)
            .unwrap()
            .online
    })
    .await;
    assert_eq!(activity(&o, &busy_id), None);
    assert!(activity(&o, &quiet_id).is_some());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn real_helper_reports_its_persons_mouse_and_keyboard_use() {
    let s = start_server().await;
    let cfg_dir = farlink::util::unique_temp_dir("farlink-e2e-host");
    let cfg = HostConfig {
        server_url: s.url.clone(),
        enroll_token: Some(s.relay.enroll_token()),
        machine_id: None,
        secret: None,
        install_id: None,
    };
    tokio::spawn(run_agent(
        cfg_dir.join("host.json"),
        cfg,
        HostOptions {
            demo: true,
            no_update: true,
        },
    ));
    // The demo computer's pretend user moves the mouse and types; the helper
    // tells the relay every few seconds.
    let wait = farlink::activity::SEND_EVERY * 3;
    let start = std::time::Instant::now();
    let activity = loop {
        let o = s.overview().await;
        if let Some(a) = o
            .machines
            .iter()
            .find(|m| m.online)
            .and_then(|m| m.activity)
            .filter(|a| a.score() > 0.0)
        {
            break a;
        }
        assert!(
            start.elapsed() < wait,
            "no activity from the host within {wait:?}"
        );
        tokio::time::sleep(Duration::from_millis(200)).await;
    };
    assert!(activity.mouse > 0.0, "{activity:?}");
}

/// On the direct path the relay sees none of the session's messages: the
/// helper reports what was done on its relay socket, so the audit log still
/// has it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_audit_log_hears_what_happens_on_the_direct_path() {
    use farlink::net::{ConnState, SessionHandle, Target};
    use farlink::proto::InputEvent;
    let s = start_server().await;
    let machine = real_helper(&s).await;
    let target = Target::Admin {
        server: s.url.clone(),
        token: s.admin.clone(),
        machine_id: machine.clone(),
        view_only: false,
        mcp: false,
    };
    let h = SessionHandle::start(
        target,
        farlink::quality::Quality::preset(farlink::quality::Preset::Fast),
        true,
        std::sync::Arc::new(|| {}),
    );
    wait_for(&h, "direct path", |sh| {
        sh.state == ConnState::Live && sh.route.is_direct()
    })
    .await;

    let dir = farlink::util::unique_temp_dir("farlink-e2e-audit");
    let made = dir.join("made-on-direct-path");
    h.mkdir_remote(&made.display().to_string());
    h.send(SessionMsg::Input {
        event: InputEvent::Key {
            key: "a".into(),
            down: true,
        },
    });
    h.send(SessionMsg::Input {
        event: InputEvent::Key {
            key: "a".into(),
            down: false,
        },
    });
    h.send(SessionMsg::Input {
        event: InputEvent::Text {
            text: "secret-typed".into(),
        },
    });
    h.send_clipboard("copied secret");
    for _ in 0..100 {
        if made.is_dir() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(made.is_dir());
    assert!(
        h.shared.lock().unwrap().route.is_direct(),
        "all of this on the direct path"
    );
    drop(h);

    // The helper's last reports (the input count) may come after the
    // disconnect entry: the relay reads them for up to 5 s more.
    let mut lines = Vec::new();
    for _ in 0..200 {
        let (l, _) = s.relay.audit.search(
            &farlink::audit::Filter {
                machine: Some(machine.clone()),
                ..Default::default()
            },
            100,
        );
        lines = l;
        if ["disconnect", "input"].iter().all(|e| {
            lines
                .iter()
                .any(|l| l.contains(&format!(r#""event":"{e}""#)))
        }) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let log = lines.join("\n");
    let event = |e: &str| {
        lines
            .iter()
            .find(|l| l.contains(&format!(r#""event":"{e}""#)))
            .unwrap_or_else(|| panic!("no {e} in\n{log}"))
    };
    assert!(event("connect").contains(r#""client":"app""#), "{log}");
    assert!(event("path").contains(r#""path":"direct""#), "{log}");
    assert!(event("mkdir").contains("made-on-direct-path"), "{log}");
    assert!(event("clipboard_in").contains(r#""chars":13"#), "{log}");
    // Typing is counted when the session ends (or once a minute), never kept.
    assert!(
        event("input").contains(r#""chars":12"#) && event("input").contains(r#""keys":1"#),
        "{log}"
    );
    assert!(
        !log.contains("secret"),
        "typed and copied text never reach the log:\n{log}"
    );
    let _ = std::fs::remove_dir_all(dir);
}

/// The audit page and its API: administrator only, filters, files, the
/// client a sign-in came from.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_audit_page_and_api_are_for_the_administrator() {
    let s = start_server().await;
    let (base, admin) = (s.url.clone(), s.admin.clone());
    blocking(move || {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .into();
        // The page and its script; the web admin links to it.
        let (status, page, _) = get_as(&format!("{base}/audit"), "");
        assert_eq!(status, 200);
        let page = String::from_utf8_lossy(&page);
        assert!(
            page.contains("/assets/audit.js") && page.contains("Audit log"),
            "{page}"
        );
        let (status, js, ct) = get_as(&format!("{base}/assets/audit.js"), "");
        assert_eq!(
            (status, ct.as_str()),
            (200, "text/javascript; charset=utf-8")
        );
        assert!(String::from_utf8_lossy(&js).contains("/api/audit?"));
        let r = agent.get(&format!("{base}/audit")).call().unwrap();
        assert!(
            r.headers().get("content-security-policy").is_some(),
            "the usual protections"
        );
        let (_, admin_html, _) = get_as(&format!("{base}/"), "");
        assert!(
            String::from_utf8_lossy(&admin_html).contains("<a href=\"/audit\""),
            "the top bar links to it"
        );
        // Every page has the same top menu, with its own item marked.
        for (path, item) in [
            ("/", "Computers"),
            ("/users", "Users"),
            ("/version", "Version"),
            ("/logs", "Installation logs"),
            ("/audit", "Audit log"),
        ] {
            let (status, html, _) = get_as(&format!("{base}{path}"), "");
            assert_eq!(status, 200, "{path}");
            let html = String::from_utf8_lossy(&html);
            assert!(!html.contains("<!--header-->"), "{path}");
            for other in ["/users", "/logs", "/audit", "/version"] {
                assert!(
                    html.contains(&format!("<a href=\"{other}\"")),
                    "{path} links to {other}"
                );
            }
            assert!(
                html.contains("aria-current=\"page\" title=")
                    && html.matches("aria-current").count() == 1,
                "{path}"
            );
            assert!(
                html.contains("aria-current=\"page\"")
                    && html
                        .split("aria-current=\"page\"")
                        .nth(1)
                        .unwrap()
                        .split("</a>")
                        .next()
                        .unwrap()
                        .contains(&format!(">{item}")),
                "{path}: {item}"
            );
            // The relay's version beside "Version", the live count beside "Users".
            assert!(
                html.contains(&format!(
                    "Version<small class=\"ver\" title=\"Relay server version\">v{}</small></a>",
                    farlink::VERSION
                )),
                "{path}: version beside Version"
            );
            assert!(
                html.contains("Users<span class=\"count hidden\" id=\"navConnected\"")
                    && html.contains("/assets/live.js"),
                "{path}: live count beside Users"
            );
        }
        let (_, admin_js, _) = get_as(&format!("{base}/assets/admin.js"), "");
        assert!(
            String::from_utf8_lossy(&admin_js).contains("'/audit#machine='"),
            "each computer's menu links to its log"
        );

        // A wrong password from a browser, then the people.
        let wrong = agent
            .post(&format!("{base}/api/login"))
            .header("Origin", base.as_str())
            .send_json(serde_json::json!({"username": "", "password": "nope"}))
            .unwrap();
        assert_eq!(wrong.status().as_u16(), 401);
        ureq::post(&format!("{base}/api/users"))
            .header("Authorization", &format!("Bearer {admin}"))
            .send_json(
                serde_json::json!({"name": "Anna", "login": "anna", "password": "anna-pass-1"}),
            )
            .unwrap();
        let anna = farlink::net::Api::login(&base, "anna", "anna-pass-1").unwrap();

        // Nobody else reads it.
        for path in [
            "/api/audit",
            "/api/audit/files",
            "/api/audit/files/2026-11-30.jsonl",
        ] {
            assert_eq!(
                get_as(&format!("{base}{path}"), "").0,
                401,
                "{path} without a sign-in"
            );
            assert_eq!(
                get_as(&format!("{base}{path}"), &anna).0,
                401,
                "{path} for a person"
            );
        }

        let search = |q: &str| -> serde_json::Value {
            let (status, body, _) = get_as(&format!("{base}/api/audit?{q}"), &admin);
            assert_eq!(status, 200, "{q}: {}", String::from_utf8_lossy(&body));
            serde_json::from_slice(&body).unwrap()
        };
        let lines = |v: &serde_json::Value| -> Vec<serde_json::Value> {
            v["lines"]
                .as_array()
                .unwrap()
                .iter()
                .map(|l| serde_json::from_str(l.as_str().unwrap()).unwrap())
                .collect()
        };
        let all = lines(&search(""));
        let events: Vec<&str> = all.iter().map(|l| l["event"].as_str().unwrap()).collect();
        assert_eq!(
            events,
            ["sign_in", "sign_in_failed", "account_add", "sign_in"],
            "oldest first: {all:?}"
        );
        assert_eq!(
            (all[0]["role"].as_str(), all[0]["client"].as_str()),
            (Some("admin"), Some("app"))
        );
        assert_eq!(
            (all[1]["name"].as_str(), all[1]["client"].as_str()),
            (Some("admin"), Some("browser"))
        );
        assert_eq!(all[1]["ip"], "127.0.0.1");
        assert_eq!(
            (all[2]["role"].as_str(), all[2]["login"].as_str()),
            (Some("admin"), Some("anna")),
            "who added her"
        );
        assert_eq!(
            (all[3]["role"].as_str(), all[3]["user"].as_str()),
            (Some("person"), Some("Anna"))
        );

        // Filters: text (any case), days, how many.
        assert_eq!(lines(&search("q=ANNA")).len(), 2, "added, then signed in");
        let today = farlink::audit::day_of(farlink::util::now_secs());
        assert_eq!(lines(&search(&format!("from={today}&to={today}"))).len(), 4);
        assert_eq!(lines(&search("to=2001-01-01")).len(), 0);
        let newest = search("limit=1");
        assert_eq!(
            (lines(&newest)[0]["user"].as_str(), newest["more"].as_bool()),
            (Some("Anna"), Some(true))
        );
        assert_eq!(
            get_as(&format!("{base}/api/audit?from=30.11.2026"), &admin).0,
            400
        );
        assert_eq!(lines(&search("machine=nothing-here")).len(), 0);

        // Files: today's, as stored; nothing else is served.
        let (_, files, _) = get_as(&format!("{base}/api/audit/files"), &admin);
        let files: serde_json::Value = serde_json::from_slice(&files).unwrap();
        let name = format!("{today}.jsonl");
        assert_eq!(files["files"][0]["name"], name, "{files}");
        let (status, body, ct) = get_as(&format!("{base}/api/audit/files/{name}"), &admin);
        assert_eq!((status, ct.as_str()), (200, "application/x-ndjson"));
        assert_eq!(String::from_utf8_lossy(&body).lines().count(), 4);
        for bad in ["state.json", "..%2Fstate.json", "2026-11-30.txt", "x.jsonl"] {
            assert_eq!(
                get_as(&format!("{base}/api/audit/files/{bad}"), &admin).0,
                404,
                "{bad}"
            );
        }
    })
    .await;
}

async fn delete_as(s: &TestServer, path: &str, token: &str) -> (u16, serde_json::Value) {
    let (url, token) = (format!("{}{path}", s.url), token.to_string());
    blocking(move || {
        let agent: ureq::Agent = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .into();
        let mut r = agent
            .delete(&url)
            .header("Authorization", &format!("Bearer {token}"))
            .call()
            .unwrap();
        (
            r.status().as_u16(),
            r.body_mut().read_json().unwrap_or_default(),
        )
    })
    .await
}

async fn sign_in(s: &TestServer, login: &str, password: &str) -> String {
    let (url, login, password) = (s.url.clone(), login.to_string(), password.to_string());
    blocking(move || farlink::net::Api::login(&url, &login, &password).unwrap()).await
}

async fn overview_as(s: &TestServer, token: &str) -> Result<Overview, String> {
    let api = farlink::net::Api {
        server: s.url.clone(),
        token: token.to_string(),
    };
    blocking(move || api.overview().map_err(|e| e.to_string())).await
}

/// A second administrator (the owner's brother) and users who share
/// computers: roles, computer lists, what each sees, and that nobody locks
/// themselves out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn administrators_and_users_are_managed_on_the_relay() {
    let s = start_server().await;
    let (mut agent_a, pc_a, secret_a) =
        fake_host_with(&s, &s.relay.enroll_token(), "OFFICE-A").await;
    let (_agent_b, pc_b, _) = fake_host_with(&s, &s.relay.enroll_token(), "OFFICE-B").await;
    let (_agent_c, pc_c, _) = fake_host_with(&s, &s.relay.enroll_token(), "OFFICE-C").await;

    // The built-in admin adds the brother as an administrator, and two users.
    let (code, bro) = post_json(&s, "/api/users", &s.admin, serde_json::json!({"name": "Brother", "login": "bro", "password": "bro-pass-1", "role": "admin"})).await;
    assert_eq!(code, 200, "{bro}");
    assert_eq!(bro["role"], "admin");
    let bro_id = bro["id"].as_str().unwrap().to_string();
    let (_, anna) = post_json(
        &s,
        "/api/users",
        &s.admin,
        serde_json::json!({"name": "Anna", "login": "anna", "password": "anna-pass-1"}),
    )
    .await;
    let_users_in(&s).await;
    assert_eq!(
        anna["role"], "user",
        "a new account is a user unless said otherwise"
    );
    let anna_id = anna["id"].as_str().unwrap().to_string();
    let (code, _) = post_json(
        &s,
        "/api/users",
        &s.admin,
        serde_json::json!({"name": "X", "login": "x", "password": "x-pass-12", "role": "root"}),
    )
    .await;
    assert_eq!(code, 400, "only admin or user");

    // The brother signs in (as the desktop app does) and is an administrator:
    // every computer, every account, by his own name.
    let bro_t = sign_in(&s, "bro", "bro-pass-1").await;
    let o = overview_as(&s, &bro_t).await.unwrap();
    assert_eq!(
        (o.role.as_str(), o.user_name.as_str(), o.user_id.as_str()),
        ("admin", "Brother", bro_id.as_str())
    );
    assert_eq!(o.machines.len(), 3);
    assert!(!o.install_url.is_empty());
    let roles: Vec<(String, String)> = o
        .users
        .iter()
        .map(|u| (u.login.clone(), u.role.clone()))
        .collect();
    assert_eq!(
        roles,
        [
            ("anna".to_string(), "user".to_string()),
            ("bro".into(), "admin".into())
        ]
    );
    assert_eq!(
        s.overview().await.user_id,
        "",
        "the built-in admin has no account id"
    );

    // He manages accounts too: adds Olga and gives computers out (shared).
    let (code, olga) = post_json(
        &s,
        "/api/users",
        &bro_t,
        serde_json::json!({"name": "Olga", "login": "olga", "password": "olga-pass-1"}),
    )
    .await;
    assert_eq!(code, 200, "{olga}");
    let olga_id = olga["id"].as_str().unwrap().to_string();
    assert_eq!(
        post_json(
            &s,
            &format!("/api/users/{anna_id}/machines"),
            &bro_t,
            serde_json::json!({"machines": [pc_a, pc_b]})
        )
        .await
        .0,
        200
    );
    assert_eq!(
        post_json(
            &s,
            &format!("/api/machines/{pc_a}/users"),
            &bro_t,
            serde_json::json!({"users": [anna_id, olga_id]})
        )
        .await
        .0,
        200
    );
    assert_eq!(
        post_json(
            &s,
            &format!("/api/users/{anna_id}/machines"),
            &bro_t,
            serde_json::json!({"machines": ["ghost"]})
        )
        .await
        .0,
        400
    );
    let o = s.overview().await;
    let names = |id: &str| {
        o.machines
            .iter()
            .find(|m| m.machine.id == id)
            .unwrap()
            .user_names
            .clone()
    };
    assert_eq!(names(&pc_a), ["Anna", "Olga"]);
    assert_eq!(names(&pc_b), ["Anna"]);
    assert!(names(&pc_c).is_empty());
    assert_eq!(
        o.users
            .iter()
            .find(|u| u.id == anna_id)
            .unwrap()
            .machines
            .len(),
        2
    );

    // Anna sees her two, Olga the shared one; neither can manage anything.
    let_users_in(&s).await;
    let anna_t = sign_in(&s, "anna", "anna-pass-1").await;
    let olga_t = sign_in(&s, "olga", "olga-pass-1").await;
    let mut mine: Vec<String> = overview_as(&s, &anna_t)
        .await
        .unwrap()
        .machines
        .iter()
        .map(|m| m.machine.id.clone())
        .collect();
    mine.sort();
    let mut want = vec![pc_a.clone(), pc_b.clone()];
    want.sort();
    assert_eq!(mine, want);
    let olgas = overview_as(&s, &olga_t).await.unwrap();
    assert_eq!(olgas.machines.len(), 1);
    assert_eq!(olgas.role, "user");
    assert_eq!(
        post_json(
            &s,
            "/api/users",
            &anna_t,
            serde_json::json!({"name": "Y", "login": "y", "password": "y-pass-123"})
        )
        .await
        .0,
        401
    );
    assert_eq!(
        post_json(
            &s,
            &format!("/api/users/{anna_id}/role"),
            &anna_t,
            serde_json::json!({"role": "admin"})
        )
        .await
        .0,
        401
    );
    assert_eq!(
        post_json(
            &s,
            &format!("/api/users/{anna_id}/machines"),
            &anna_t,
            serde_json::json!({"machines": [pc_c]})
        )
        .await
        .0,
        401
    );
    assert_eq!(
        post_json(
            &s,
            &format!("/api/machines/{pc_c}/users"),
            &olga_t,
            serde_json::json!({"users": [olga_id]})
        )
        .await
        .0,
        401
    );
    assert!(
        connect_async(s.ws(&format!("/ws/view/{pc_c}?token={anna_t}")))
            .await
            .is_err(),
        "not hers"
    );

    // The brother can't lock himself out; the built-in admin always stays.
    assert_eq!(
        post_json(
            &s,
            &format!("/api/users/{bro_id}/role"),
            &bro_t,
            serde_json::json!({"role": "user"})
        )
        .await
        .0,
        400
    );
    assert_eq!(
        delete_as(&s, &format!("/api/users/{bro_id}"), &bro_t)
            .await
            .0,
        400
    );
    // Changing his own password keeps him signed in here, nowhere else.
    let bro_elsewhere = sign_in(&s, "bro", "bro-pass-1").await;
    assert_eq!(
        post_json(
            &s,
            &format!("/api/users/{bro_id}/password"),
            &bro_t,
            serde_json::json!({"password": "bro-pass-2"})
        )
        .await
        .0,
        200
    );
    assert!(overview_as(&s, &bro_t).await.is_ok());
    assert!(overview_as(&s, &bro_elsewhere).await.is_err());

    // An administrator's session gets the shell; made a user, it is closed at
    // once and he reaches no computer (none were given to him).
    let url = s.ws(&format!("/ws/view/{pc_a}?token={bro_t}"));
    let viewer_task = tokio::spawn(async move { connect_async(url).await.unwrap().0 });
    let (_host, _) = accept_session(&s, &mut agent_a, &pc_a, &secret_a).await;
    let mut viewer = viewer_task.await.unwrap();
    let _hello: SessionMsg = next_json(&mut viewer).await;
    let in_session = s.overview().await.sessions;
    assert_eq!(in_session[0]["who"], "Brother");
    assert_eq!(
        post_json(
            &s,
            &format!("/api/users/{bro_id}/role"),
            &s.admin,
            serde_json::json!({"role": "user"})
        )
        .await
        .0,
        200
    );
    let reason = loop {
        if let SessionMsg::Closed { reason } = next_json::<SessionMsg>(&mut viewer).await {
            break reason;
        }
    };
    assert!(reason.contains("access was changed"), "{reason}");
    let o = overview_as(&s, &bro_t).await.unwrap();
    assert_eq!(o.role, "user", "the same sign-in, now a user");
    assert!(o.machines.is_empty() && o.users.is_empty());
    assert_eq!(
        post_json(
            &s,
            "/api/users",
            &bro_t,
            serde_json::json!({"name": "Z", "login": "z", "password": "z-pass-123"})
        )
        .await
        .0,
        401
    );

    // Taking a computer from Anna disconnects her from it.
    let url = s.ws(&format!("/ws/view/{pc_a}?token={anna_t}"));
    let viewer_task = tokio::spawn(async move { connect_async(url).await.unwrap().0 });
    let (_host, _) = accept_session(&s, &mut agent_a, &pc_a, &secret_a).await;
    let mut viewer = viewer_task.await.unwrap();
    let _hello: SessionMsg = next_json(&mut viewer).await;
    assert_eq!(
        post_json(
            &s,
            &format!("/api/users/{anna_id}/machines"),
            &s.admin,
            serde_json::json!({"machines": [pc_b]})
        )
        .await
        .0,
        200
    );
    let reason = loop {
        if let SessionMsg::Closed { reason } = next_json::<SessionMsg>(&mut viewer).await {
            break reason;
        }
    };
    assert!(reason.contains("can't use this computer"), "{reason}");
    assert!(
        overview_as(&s, &olga_t).await.unwrap().machines.len() == 1,
        "Olga keeps the shared one"
    );

    // Removing an account ends its sign-in; the audit log names who did what.
    assert_eq!(
        delete_as(&s, &format!("/api/users/{olga_id}"), &s.admin)
            .await
            .0,
        200
    );
    assert!(overview_as(&s, &olga_t).await.is_err());
    let mut found = Vec::new();
    for _ in 0..100 {
        found = s
            .relay
            .audit
            .search(
                &farlink::audit::Filter {
                    text: Some("account".into()),
                    ..Default::default()
                },
                100,
            )
            .0;
        if found.iter().any(|l| l.contains("account_remove")) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    let line = |event: &str| {
        found
            .iter()
            .find(|l| l.contains(&format!("\"event\":\"{event}\"")))
            .cloned()
            .unwrap_or_default()
    };
    assert!(
        line("account_add").contains("\"account_role\":\"admin\""),
        "{found:?}"
    );
    let by_bro = found
        .iter()
        .find(|l| l.contains("\"login\":\"olga\"") && l.contains("account_add"))
        .unwrap();
    assert!(
        by_bro.contains("\"role\":\"admin\"") && by_bro.contains("\"user\":\"Brother\""),
        "{by_bro}"
    );
    assert!(line("account_role").contains("\"account_role\":\"user\""));
    assert!(line("account_password").contains("bro"));
    assert!(line("account_computers").contains("OFFICE-B"));
    assert!(line("account_remove").contains("olga"));
}

/// The built-in "admin": its password changes from the web page, and it is
/// turned off once the owner has an Administrator account of their own
/// (and on again later, with a new password).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_built_in_admin_changes_password_and_can_be_turned_off_and_on() {
    let s = start_server().await;
    let (mut agent, pc, secret) = fake_host(&s).await;

    // A new password: this sign-in stays, the others end.
    let other_admin = sign_in(&s, "admin", &{
        assert_eq!(
            post_json(
                &s,
                "/api/admin/password",
                &s.admin,
                serde_json::json!({"password": "short"})
            )
            .await
            .0,
            400
        );
        assert_eq!(
            post_json(
                &s,
                "/api/admin/password",
                &s.admin,
                serde_json::json!({"password": "admin-pass-1"})
            )
            .await
            .0,
            200
        );
        "admin-pass-1".to_string()
    })
    .await;
    assert!(
        overview_as(&s, &s.admin).await.is_ok(),
        "the one changing it stays signed in"
    );
    assert_eq!(login_status(&s.url, "admin", "admin-pass-1"), 200);

    // Off needs another administrator; a user doesn't count.
    let off = serde_json::json!({"off": true});
    let (status, body) = post_json(&s, "/api/admin/off", &s.admin, off.clone()).await;
    assert_eq!(status, 400, "{body}");
    assert_eq!(post_json(&s, "/api/users", &s.admin, serde_json::json!({"name": "Anna", "login": "anna", "password": "anna-pass-1", "role": "user"})).await.0, 200);
    let anna = sign_in(&s, "anna", "anna-pass-1").await;
    assert_eq!(
        post_json(&s, "/api/admin/off", &s.admin, off.clone())
            .await
            .0,
        400
    );
    assert_eq!(
        post_json(&s, "/api/admin/off", &anna, off.clone()).await.0,
        401,
        "users never"
    );
    assert_eq!(
        post_json(
            &s,
            "/api/admin/password",
            &anna,
            serde_json::json!({"password": "anna-owns-it"})
        )
        .await
        .0,
        401
    );
    let (_, me) = post_json(&s, "/api/users", &s.admin, serde_json::json!({"name": "Owner", "login": "owner", "password": "owner-pass-1", "role": "admin"})).await;
    let me_id = me["id"].as_str().unwrap().to_string();
    let owner = sign_in(&s, "owner", "owner-pass-1").await;
    assert!(!overview_as(&s, &owner).await.unwrap().admin_off);
    assert!(!overview_as(&s, &anna).await.unwrap().admin_off);

    // "admin" has a screen open: turning it off ends that too.
    let url = s.ws(&format!("/ws/view/{pc}?token={}", s.admin));
    let viewer_task = tokio::spawn(async move { connect_async(url).await.unwrap().0 });
    let (_host, _) = accept_session(&s, &mut agent, &pc, &secret).await;
    let mut viewer = viewer_task.await.unwrap();
    let _hello: SessionMsg = next_json(&mut viewer).await;
    assert_eq!(
        post_json(&s, "/api/admin/off", &s.admin, off.clone())
            .await
            .0,
        200
    );
    let reason = loop {
        if let SessionMsg::Closed { reason } = next_json::<SessionMsg>(&mut viewer).await {
            break reason;
        }
    };
    assert!(reason.contains("turned off"), "{reason}");
    assert!(overview_as(&s, &s.admin).await.is_err(), "its sign-ins end");
    assert!(overview_as(&s, &other_admin).await.is_err());
    assert_eq!(login_status(&s.url, "admin", "admin-pass-1"), 401);
    assert_eq!(login_status(&s.url, "", "admin-pass-1"), 401);
    assert!(
        overview_as(&s, &owner).await.unwrap().admin_off,
        "the owner sees it is off"
    );
    assert!(
        !overview_as(&s, &anna).await.unwrap().admin_off,
        "users don't"
    );
    assert_eq!(
        post_json(
            &s,
            "/api/admin/password",
            &owner,
            serde_json::json!({"password": "admin-pass-2"})
        )
        .await
        .0,
        400
    );

    // The last administrator stays one while "admin" is off.
    assert_eq!(
        post_json(
            &s,
            &format!("/api/users/{me_id}/role"),
            &owner,
            serde_json::json!({"role": "user"})
        )
        .await
        .0,
        400
    );

    // On again, later: only with a new password.
    assert_eq!(
        post_json(
            &s,
            "/api/admin/off",
            &owner,
            serde_json::json!({"off": false})
        )
        .await
        .0,
        400
    );
    assert_eq!(
        post_json(
            &s,
            "/api/admin/off",
            &owner,
            serde_json::json!({"off": false, "password": "admin-pass-3"})
        )
        .await
        .0,
        200
    );
    assert_eq!(
        login_status(&s.url, "admin", "admin-pass-1"),
        401,
        "the old password is gone"
    );
    let admin = sign_in(&s, "admin", "admin-pass-3").await;
    assert!(!overview_as(&s, &admin).await.unwrap().admin_off);

    // The audit log says who did it.
    let mut found = Vec::new();
    for _ in 0..100 {
        found = s
            .relay
            .audit
            .search(
                &farlink::audit::Filter {
                    text: Some("admin_".into()),
                    ..Default::default()
                },
                100,
            )
            .0;
        if found
            .iter()
            .filter(|l| l.contains("\"event\":\"admin_off\""))
            .count()
            == 2
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
    assert!(
        found
            .iter()
            .any(|l| l.contains("\"event\":\"admin_password\"")),
        "{found:?}"
    );
    assert!(
        found.iter().any(|l| l.contains("\"event\":\"admin_off\"")
            && l.contains("\"on\":false")
            && l.contains("\"user\":\"admin\"")),
        "{found:?}"
    );
    assert!(
        found.iter().any(|l| l.contains("\"event\":\"admin_off\"")
            && l.contains("\"on\":true")
            && l.contains("\"user\":\"Owner\"")),
        "{found:?}"
    );
    let page = include_str!("../src/web/audit.js");
    for event in ["admin_password", "admin_off"] {
        assert!(
            page.contains(&format!("case '{event}':")),
            "web/audit.js has no words for {event}"
        );
    }
}

/// Restart / shut down: administrators only, the helper's answer decides the
/// reply, every try is in the audit log, and the demo helper takes it without
/// switching anything off.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn administrators_restart_and_shut_down_computers() {
    use farlink::proto::PowerAction;
    let s = start_server().await;
    let (mut host, id, _) = fake_host(&s).await;
    quiet(&mut host).await;

    // Nobody but an administrator: no sign-in, a person (even one it belongs to).
    let path = format!("/api/machines/{id}/restart");
    assert_eq!(
        post_json(&s, &path, "not-a-session", serde_json::json!({}))
            .await
            .0,
        401
    );
    let (base, admin) = (s.url.clone(), s.admin.clone());
    blocking(move || {
        ureq::post(&format!("{base}/api/users"))
            .header("Authorization", &format!("Bearer {admin}"))
            .send_json(
                serde_json::json!({"name": "Anna", "login": "anna", "password": "anna-pass-1"}),
            )
            .unwrap();
    })
    .await;
    let_users_in(&s).await;
    let anna = mine_token(&s).await;
    assert_eq!(
        post_json(&s, &path, &anna, serde_json::json!({})).await.0,
        401
    );
    assert_eq!(
        post_json(
            &s,
            "/api/machines/nope/shutdown",
            &s.admin,
            serde_json::json!({})
        )
        .await
        .0,
        404
    );
    quiet(&mut host).await;

    // Restart: the helper is told and says it is done.
    let (api, pc) = (s.api(), id.clone());
    let asked = tokio::spawn(blocking(move || api.power(&pc, PowerAction::Restart)));
    let AgentMsg::Power { req, action } = next_json::<AgentMsg>(&mut host).await else {
        panic!("expected power")
    };
    assert_eq!(action, PowerAction::Restart);
    send(
        &mut host,
        &AgentMsg::PowerDone {
            req: req + 1,
            error: None,
        },
    )
    .await; // not its question
    send(&mut host, &AgentMsg::PowerDone { req, error: None }).await;
    asked.await.unwrap().unwrap();

    // Shut down, refused by the system: the administrator reads why.
    let (api, pc) = (s.api(), id.clone());
    let asked = tokio::spawn(blocking(move || api.power(&pc, PowerAction::Shutdown)));
    let AgentMsg::Power { req, action } = next_json::<AgentMsg>(&mut host).await else {
        panic!("expected power")
    };
    assert_eq!(action, PowerAction::Shutdown);
    send(
        &mut host,
        &AgentMsg::PowerDone {
            req,
            error: Some("Access is denied.".into()),
        },
    )
    .await;
    let e = asked.await.unwrap().unwrap_err().to_string();
    assert!(e.contains("Access is denied."), "{e}");

    let (lines, _) = s.relay.audit.search(
        &farlink::audit::Filter {
            machine: Some(id.clone()),
            ..Default::default()
        },
        100,
    );
    let log = lines.join("\n");
    assert!(log.contains(r#""event":"restart""#), "{log}");
    assert!(
        log.contains(r#""event":"shutdown""#) && log.contains("Access is denied."),
        "{log}"
    );

    // Offline: refused at once.
    drop(host);
    overview_until(&s, "offline", |o| !view(o, &id).online).await;
    let (api, pc) = (s.api(), id.clone());
    let e = blocking(move || api.power(&pc, PowerAction::Restart))
        .await
        .unwrap_err()
        .to_string();
    assert!(e.contains("offline"), "{e}");

    // A real (demo) helper answers without switching anything off.
    let real = real_helper(&s).await;
    let api = s.api();
    blocking(move || api.power(&real, PowerAction::Restart))
        .await
        .unwrap();
}

/// Uninstall the host: administrators only, only with the computer's name
/// typed (checked by the relay, the helper is never asked otherwise), the
/// helper's answer decides, a done one is gone from the list, and every try
/// is in the audit log. The demo helper says yes without removing anything.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn administrators_uninstall_the_host_after_typing_the_computer_name() {
    let s = start_server().await;
    let (mut host, id, _) = fake_host(&s).await;
    quiet(&mut host).await;
    let name = view(&s.overview().await, &id).machine.name;
    let path = format!("/api/machines/{id}/uninstall");
    let right = serde_json::json!({ "confirm": name.to_lowercase() });

    // Nobody but an administrator.
    assert_eq!(
        post_json(&s, &path, "not-a-session", right.clone()).await.0,
        401
    );
    let (base, admin) = (s.url.clone(), s.admin.clone());
    blocking(move || {
        ureq::post(&format!("{base}/api/users"))
            .header("Authorization", &format!("Bearer {admin}"))
            .send_json(
                serde_json::json!({"name": "Anna", "login": "anna", "password": "anna-pass-1"}),
            )
            .unwrap();
    })
    .await;
    let_users_in(&s).await;
    let anna = mine_token(&s).await;
    assert_eq!(post_json(&s, &path, &anna, right.clone()).await.0, 401);
    assert_eq!(
        post_json(&s, "/api/machines/nope/uninstall", &s.admin, right.clone())
            .await
            .0,
        404
    );

    // Not the computer's name (or nothing): refused, the helper never hears of it.
    for wrong in [
        serde_json::json!({ "confirm": "DELETE" }),
        serde_json::json!({ "confirm": "" }),
        serde_json::json!({}),
    ] {
        let (status, body) = post_json(&s, &path, &s.admin, wrong).await;
        assert_eq!(status, 400, "{body}");
        assert!(body["error"].as_str().unwrap().contains(&name), "{body}");
    }
    quiet(&mut host).await;

    // The helper refuses (e.g. not run by its service): the administrator
    // reads why, the computer stays.
    let (api, pc, typed) = (s.api(), id.clone(), name.clone());
    let asked = tokio::spawn(blocking(move || api.uninstall(&pc, &typed)));
    let AgentMsg::Uninstall { req } = next_json::<AgentMsg>(&mut host).await else {
        panic!("expected uninstall")
    };
    send(
        &mut host,
        &AgentMsg::UninstallDone {
            req,
            error: Some("not started by its Windows service".into()),
        },
    )
    .await;
    let e = asked.await.unwrap().unwrap_err().to_string();
    assert!(e.contains("not started by its Windows service"), "{e}");
    assert!(view(&s.overview().await, &id).online);

    // Done: the helper is told it is no longer wanted, the computer is gone.
    let (api, pc, typed) = (s.api(), id.clone(), format!("  {name} "));
    let asked = tokio::spawn(blocking(move || api.uninstall(&pc, &typed)));
    let AgentMsg::Uninstall { req } = next_json::<AgentMsg>(&mut host).await else {
        panic!("expected uninstall")
    };
    send(
        &mut host,
        &AgentMsg::UninstallDone {
            req: req + 1,
            error: None,
        },
    )
    .await; // not its question
    send(&mut host, &AgentMsg::UninstallDone { req, error: None }).await;
    asked.await.unwrap().unwrap();
    assert!(matches!(
        next_json::<AgentMsg>(&mut host).await,
        AgentMsg::Rejected { .. }
    ));
    let o = s.overview().await;
    assert!(
        o.machines.iter().all(|m| m.machine.id != id),
        "still listed"
    );

    let (lines, _) = s.relay.audit.search(
        &farlink::audit::Filter {
            machine: Some(id.clone()),
            ..Default::default()
        },
        100,
    );
    let log = lines.join("\n");
    assert_eq!(log.matches(r#""event":"uninstall""#).count(), 2, "{log}");
    assert!(log.contains("not started by its Windows service"), "{log}");
    let page = include_str!("../src/web/audit.js");
    assert!(page.contains("case 'uninstall':"));

    // Offline: refused at once.
    let (mut other, other_id, _) = fake_host_with(&s, &s.relay.enroll_token(), "LAPTOP").await;
    quiet(&mut other).await;
    drop(other);
    overview_until(&s, "offline", |o| !view(o, &other_id).online).await;
    let (api, pc) = (s.api(), other_id.clone());
    let e = blocking(move || api.uninstall(&pc, "LAPTOP"))
        .await
        .unwrap_err()
        .to_string();
    assert!(e.contains("offline"), "{e}");

    // A real (demo) helper answers yes without removing anything.
    let real = real_helper(&s).await;
    let real_name = view(&s.overview().await, &real).machine.name;
    let (api, pc) = (s.api(), real.clone());
    blocking(move || api.uninstall(&pc, &real_name))
        .await
        .unwrap();
    let o = s.overview().await;
    assert!(
        o.machines.iter().all(|m| m.machine.id != real),
        "still listed"
    );
}

/// The administrators' message for everyone: every helper hears it at once
/// and on connecting, a person who presses OK is listed (and every helper
/// hears that), and switching it off closes it everywhere.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_message_for_everyone_reaches_every_helper_and_is_confirmed_per_person() {
    let s = start_server().await;
    let (mut front, _, _) = fake_host_with(&s, &s.relay.enroll_token(), "FRONTDESK").await;
    let path = "/api/announcement";
    let body = serde_json::json!({"title": "Maintenance tonight", "text": "Save your work before 8 pm.", "read_secs": 1});

    // Administrators only, with a title.
    assert_eq!(
        post_json(&s, path, "not-a-session", body.clone()).await.0,
        401
    );
    assert_eq!(delete_as(&s, path, "not-a-session").await.0, 401);
    let (status, _) = post_json(&s, path, &s.admin, serde_json::json!({"title": " "})).await;
    assert_eq!(status, 400);
    quiet(&mut front).await;

    let (status, sent) = post_json(&s, path, &s.admin, body).await;
    assert_eq!(status, 200, "{sent}");
    let id = sent["message"]["id"].as_str().unwrap().to_string();
    match next_json::<AgentMsg>(&mut front).await {
        AgentMsg::Announce {
            message: Some(m),
            confirmed,
        } => {
            assert_eq!(
                (m.id.as_str(), m.title.as_str(), m.read_secs),
                (id.as_str(), "Maintenance tonight", 1)
            );
            assert!(confirmed.is_empty());
        }
        other => panic!("expected the message: {other:?}"),
    }
    // Five seconds unless the administrator says otherwise.
    assert_eq!(farlink::grants::ANNOUNCE_READ_DEFAULT, 5);

    // A helper coming online later shows it too; its person ("demo") reads it
    // and presses OK.
    let desk = helper_with(&s, s.relay.enroll_token(), "farlink-e2e-announce").await;
    let o = overview_until(&s, "confirmed", |o| {
        o.announcement
            .as_ref()
            .is_some_and(|a| !a.confirmed.is_empty())
    })
    .await;
    let a = o.announcement.unwrap();
    assert_eq!(a.message.id, id);
    assert_eq!(a.confirmed.len(), 1);
    assert_eq!(
        (
            a.confirmed[0].user.as_str(),
            a.confirmed[0].machine.as_str()
        ),
        ("demo", desk.as_str())
    );
    assert!(!a.confirmed[0].computer.is_empty());
    // Every helper hears who confirmed (the same person elsewhere is done).
    match next_json::<AgentMsg>(&mut front).await {
        AgentMsg::Announce {
            message: Some(m),
            confirmed,
        } => {
            assert_eq!(m.id, id);
            assert_eq!(confirmed, vec!["demo".to_string()]);
        }
        other => panic!("expected the confirmation: {other:?}"),
    }
    // People don't see it in their overview.
    let anna = {
        let (status, _) = post_json(
            &s,
            "/api/users",
            &s.admin,
            serde_json::json!({"name": "Anna", "login": "anna", "password": "anna-pass-1"}),
        )
        .await;
        assert_eq!(status, 200);
        sign_in(&s, "anna", "anna-pass-1").await
    };
    let_users_in(&s).await;
    let api = farlink::net::Api {
        server: s.url.clone(),
        token: anna.clone(),
    };
    assert!(
        blocking(move || api.overview().unwrap())
            .await
            .announcement
            .is_none()
    );

    // Off: closed everywhere.
    assert_eq!(delete_as(&s, path, &s.admin).await.0, 200);
    match next_json::<AgentMsg>(&mut front).await {
        AgentMsg::Announce { message: None, .. } => {}
        other => panic!("expected the message to close: {other:?}"),
    }
    assert!(s.overview().await.announcement.is_none());

    let (lines, _) = s
        .relay
        .audit
        .search(&farlink::audit::Filter::default(), 100);
    let log = lines.join("\n");
    for event in ["announce", "announce_confirmed", "announce_off"] {
        assert!(
            log.contains(&format!(r#""event":"{event}""#)),
            "{event}: {log}"
        );
    }
    assert!(log.contains(r#""person":"demo""#), "{log}");
}

#[tokio::test]
async fn activity_history_is_kept_and_shown_to_administrators_only() {
    use farlink::activity::{SLOT_SECS, Slot};
    use farlink::activity_history::{DAY_STARTS_AT, KEEP_DAYS};
    let s = start_server().await;
    let (base, admin) = (s.url.clone(), s.admin.clone());
    let created: serde_json::Value = blocking(move || {
        ureq::post(&format!("{base}/api/users"))
            .header("Authorization", &format!("Bearer {admin}"))
            .send_json(
                serde_json::json!({"name": "Anna", "login": "anna", "password": "anna-pass-1"}),
            )
            .unwrap()
            .body_mut()
            .read_json()
            .unwrap()
    })
    .await;
    let_users_in(&s).await;
    let anna_token = created["install_url"]
        .as_str()
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_string();
    let (mut agent, pc, _) = fake_host_with(&s, &anna_token, "ANNA-PC").await;
    let history = |id: String| {
        let api = s.api();
        blocking(move || api.activity_history(&id))
    };
    // Nothing yet.
    assert!(history(pc.clone()).await.unwrap().days.is_empty());

    // Yesterday 10:00 UTC on a computer one hour ahead of UTC (11:00 there),
    // and a slot too old to keep.
    let now = farlink::util::now_secs();
    let yesterday = now - now % 86_400 - 86_400;
    let ten = yesterday + 10 * 3600;
    let slots = vec![
        Slot {
            start: now - (KEEP_DAYS + 5) * 86_400,
            offset: 60,
            mouse: 1.0,
            keys: 1,
        },
        Slot {
            start: ten,
            offset: 60,
            mouse: 2.0,
            keys: 40,
        },
        Slot {
            start: ten + SLOT_SECS,
            offset: 60,
            mouse: 0.0,
            keys: 7,
        },
    ];
    send(&mut agent, &AgentMsg::ActivitySlots { slots }).await;
    let mut view = None;
    for _ in 0..500 {
        let v = history(pc.clone()).await.unwrap();
        if !v.days.is_empty() {
            view = Some(v);
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let view = view.expect("the slots arrive in the history");
    assert_eq!(view.offset, 60);
    assert_eq!(view.zone(), "UTC+1");
    let slot = (11 - DAY_STARTS_AT as usize) * 6;
    let day = view
        .days
        .iter()
        .find(|d| !d.slots.is_empty())
        .expect("a day with use");
    assert_eq!(day.slots[slot], 50, "40 keys + 5 per screen height");
    assert_eq!(day.slots[slot + 1], 7);
    assert!(
        view.days.len() <= 3,
        "the old slot was dropped: {}",
        view.days.len()
    );
    assert!(view.quietest.is_some());
    assert!(s._dir.join(farlink::activity_history::FILE).exists());

    // Anna may use her computer but not see when it is used.
    let url = s.url.clone();
    let anna =
        blocking(move || farlink::net::Api::login(&url, "anna", "anna-pass-1").unwrap()).await;
    let api = farlink::net::Api {
        server: s.url.clone(),
        token: anna,
    };
    let id = pc.clone();
    assert!(blocking(move || api.activity_history(&id)).await.is_err());
    // An unknown computer has none.
    assert!(history("no-such-pc".into()).await.is_err());

    // A removed computer's history goes with it.
    let (base, admin, id) = (s.url.clone(), s.admin.clone(), pc.clone());
    blocking(move || {
        ureq::delete(&format!("{base}/api/machines/{id}"))
            .header("Authorization", &format!("Bearer {admin}"))
            .call()
            .unwrap();
    })
    .await;
    let mut synced = false;
    for _ in 0..20 {
        synced = s.relay.activity_history.sync().await;
        if synced {
            break;
        }
    }
    assert!(synced);
    assert_eq!(s.relay.activity_history.read(&pc, now).await, Some(vec![]));
}

#[tokio::test]
async fn programs_used_are_added_up_and_shown_to_administrators_only() {
    use farlink::app_usage::{AppTime, AppsView};
    let s = start_server().await;
    let (base, admin) = (s.url.clone(), s.admin.clone());
    let created: serde_json::Value = blocking(move || {
        ureq::post(&format!("{base}/api/users"))
            .header("Authorization", &format!("Bearer {admin}"))
            .send_json(
                serde_json::json!({"name": "Anna", "login": "anna", "password": "anna-pass-1"}),
            )
            .unwrap()
            .body_mut()
            .read_json()
            .unwrap()
    })
    .await;
    let_users_in(&s).await;
    let anna_token = created["install_url"]
        .as_str()
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_string();
    let (mut agent, pc, _) = fake_host_with(&s, &anna_token, "ANNA-PC").await;
    let apps = |token: String, id: String, days: u32| {
        let base = s.url.clone();
        blocking(move || {
            let mut r = ureq::get(&format!("{base}/api/machines/{id}/apps?days={days}"))
                .header("Authorization", &format!("Bearer {token}"))
                .call()?;
            Ok::<AppsView, ureq::Error>(r.body_mut().read_json()?)
        })
    };
    assert!(
        apps(s.admin.clone(), pc.clone(), 60)
            .await
            .unwrap()
            .apps
            .is_empty()
    );

    let today = (farlink::util::now_secs() / 86_400) as i64;
    let t = |day: i64, exe: &str, secs: u32| AppTime {
        day,
        exe: exe.into(),
        secs,
    };
    // Two reports a minute apart add up; a day 20 days ago is only in the
    // longer period.
    send(
        &mut agent,
        &AgentMsg::AppUsage {
            times: vec![t(today, "outlook.exe", 1200), t(today, "chrome.exe", 300)],
        },
    )
    .await;
    send(
        &mut agent,
        &AgentMsg::AppUsage {
            times: vec![
                t(today, "outlook.exe", 600),
                t(today - 20, "excel.exe", 1000),
            ],
        },
    )
    .await;
    let mut view = AppsView::default();
    for _ in 0..500 {
        view = apps(s.admin.clone(), pc.clone(), 60).await.unwrap();
        if view.total_secs == 3100 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(view.total_secs, 3100);
    assert_eq!(view.days_used, 2);
    let shares: Vec<(&str, u64)> = view.apps.iter().map(|a| (a.exe.as_str(), a.secs)).collect();
    assert_eq!(
        shares,
        vec![
            ("outlook.exe", 1800),
            ("excel.exe", 1000),
            ("chrome.exe", 300)
        ]
    );
    let week = apps(s.admin.clone(), pc.clone(), 7).await.unwrap();
    assert_eq!(week.days, 7);
    assert_eq!(week.total_secs, 2100);
    assert_eq!(week.apps[0].exe, "outlook.exe");
    assert!(
        (week.apps[0].pct - 85.7).abs() < 0.05,
        "{}",
        week.apps[0].pct
    );

    // Anna may use her computer but not see what she runs on it.
    let url = s.url.clone();
    let anna =
        blocking(move || farlink::net::Api::login(&url, "anna", "anna-pass-1").unwrap()).await;
    assert!(apps(anna, pc.clone(), 60).await.is_err());
    // An unknown computer has none.
    assert!(
        apps(s.admin.clone(), "no-such-pc".into(), 60)
            .await
            .is_err()
    );

    // A removed computer's programs go with it.
    let (base, admin, id) = (s.url.clone(), s.admin.clone(), pc.clone());
    blocking(move || {
        ureq::delete(&format!("{base}/api/machines/{id}"))
            .header("Authorization", &format!("Bearer {admin}"))
            .call()
            .unwrap();
    })
    .await;
    assert!(s.relay.activity_history.sync().await);
    let now = farlink::util::now_secs();
    assert_eq!(
        s.relay.activity_history.read_apps(&pc, now).await,
        Some(vec![])
    );
}

/// Waits for the relay to end the session; its reason.
async fn closed_reason(viewer: &mut Ws, within: Duration) -> Option<String> {
    tokio::time::timeout(within, async {
        loop {
            match viewer.next().await {
                Some(Ok(Message::Text(t))) => {
                    if let Ok(SessionMsg::Closed { reason }) = serde_json::from_str(&t) {
                        return reason;
                    }
                }
                Some(Ok(_)) => {}
                _ => return "socket closed without a reason".to_string(),
            }
        }
    })
    .await
    .ok()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_persons_unused_control_session_is_ended() {
    let s = start_server_with(|c| c.person_idle_secs = 2).await;
    let limit = Duration::from_secs(2);
    let (base, admin) = (s.url.clone(), s.admin.clone());
    let created: serde_json::Value = blocking(move || {
        ureq::post(&format!("{base}/api/users"))
            .header("Authorization", &format!("Bearer {admin}"))
            .send_json(
                serde_json::json!({"name": "Anna", "login": "anna", "password": "anna-pass-1"}),
            )
            .unwrap()
            .body_mut()
            .read_json()
            .unwrap()
    })
    .await;
    let_users_in(&s).await;
    let enroll = created["install_url"]
        .as_str()
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_string();
    let (mut agent, pc, secret) = fake_host_with(&s, &enroll, "ANNA-PC").await;
    let anna = mine_token(&s).await;
    let open = |path: String| {
        let url = s.ws(&path);
        tokio::spawn(async move { connect_async(url).await.unwrap().0 })
    };
    let key = SessionMsg::Input {
        event: farlink::proto::InputEvent::Key {
            key: "a".into(),
            down: true,
        },
    };
    let moved = SessionMsg::Input {
        event: farlink::proto::InputEvent::MouseMove {
            mon: 0,
            x: 0.5,
            y: 0.5,
        },
    };

    // 1. Her keys keep it open past the limit; a moving pointer alone doesn't.
    let task = open(format!("/ws/view/{pc}?token={anna}"));
    let (host, view_only) = accept_session(&s, &mut agent, &pc, &secret).await;
    assert!(!view_only);
    let mut viewer = task.await.unwrap();
    for _ in 0..8 {
        send(&mut viewer, &key).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(
        closed_reason(&mut viewer, Duration::from_millis(100))
            .await
            .is_none(),
        "typing for twice the limit: still open"
    );
    let last_key = std::time::Instant::now();
    for _ in 0..3 {
        send(&mut viewer, &moved).await;
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
    let reason = closed_reason(&mut viewer, limit * 2)
        .await
        .expect("an unused session is ended");
    let after = last_key.elapsed();
    assert!(
        after >= limit - Duration::from_millis(700) && after < limit + Duration::from_secs(1),
        "ended about the limit after the last key, pointer moves ignored: {after:?}"
    );
    assert_eq!(
        reason,
        "Disconnected: the remote computer was not used for 2 seconds"
    );
    drop(host);

    // 2. On the direct path the relay sees only the helper's reports of input:
    // they keep it open too.
    let task = open(format!("/ws/view/{pc}?token={anna}"));
    let (mut host, _) = accept_session(&s, &mut agent, &pc, &secret).await;
    let mut viewer = task.await.unwrap();
    for _ in 0..8 {
        let action = farlink::audit::Action::Input {
            keys: 3,
            clicks: 1,
            chars: 0,
            scrolls: 0,
        };
        send(&mut host, &SessionMsg::Audit { action }).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
    assert!(
        closed_reason(&mut viewer, Duration::from_millis(100))
            .await
            .is_none(),
        "in use on the computer: still open"
    );
    let reason = closed_reason(&mut viewer, limit * 2)
        .await
        .expect("ended once the reports stop");
    assert!(reason.contains("not used"), "{reason}");
    drop(host);

    // 3. Watching only (view-only) is never ended; taking control starts the clock.
    let task = open(format!("/ws/view/{pc}?token={anna}&view_only=1"));
    let (host, view_only) = accept_session(&s, &mut agent, &pc, &secret).await;
    assert!(view_only);
    let mut viewer = task.await.unwrap();
    assert!(
        closed_reason(&mut viewer, limit + Duration::from_secs(1))
            .await
            .is_none(),
        "view-only stays"
    );
    send(&mut viewer, &SessionMsg::SetViewOnly { view_only: false }).await;
    let started = std::time::Instant::now();
    let reason = closed_reason(&mut viewer, limit * 2)
        .await
        .expect("in control and unused: ended");
    assert!(reason.contains("not used"), "{reason}");
    assert!(
        started.elapsed() >= limit - Duration::from_millis(100),
        "the clock started when she took control"
    );
    drop(host);

    // 4. The administrator's sessions are never ended for being unused.
    let task = open(format!("/ws/view/{pc}?token={}", s.admin));
    let (_host, _) = accept_session(&s, &mut agent, &pc, &secret).await;
    let mut viewer = task.await.unwrap();
    assert!(
        closed_reason(&mut viewer, limit + Duration::from_secs(1))
            .await
            .is_none(),
        "administrators stay"
    );

    // The audit log says why each of hers ended.
    let audit_dir = s.relay.cfg.data_dir.join("audit");
    let text: String = std::fs::read_dir(&audit_dir)
        .unwrap()
        .filter_map(|e| std::fs::read_to_string(e.unwrap().path()).ok())
        .collect();
    let ended = text
        .lines()
        .filter(|l| l.contains(r#""event":"disconnect""#) && l.contains("not used for 2 seconds"))
        .count();
    assert_eq!(ended, 3, "{text}");
}

/// Reads Server-Sent Events from a raw HTTP connection until one named `name`.
async fn next_event(rd: &mut tokio::io::BufReader<tokio::net::TcpStream>, name: &str) -> String {
    use tokio::io::AsyncBufReadExt;
    let mut event = String::new();
    loop {
        let mut line = String::new();
        let n = tokio::time::timeout(Duration::from_secs(10), rd.read_line(&mut line))
            .await
            .expect("an event in time")
            .unwrap();
        assert!(n > 0, "stream ended");
        let line = line.trim_end();
        if let Some(e) = line.strip_prefix("event:") {
            event = e.trim().to_string();
        } else if let Some(d) = line.strip_prefix("data:")
            && event == name
        {
            return d.trim().to_string();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_web_admin_hears_how_many_are_connected_now() {
    use tokio::io::AsyncWriteExt;
    let s = start_server().await;
    let addr = s.url.trim_start_matches("http://").to_string();

    // Not signed in: refused.
    let status = blocking({
        let u = format!("{}/api/events?token=nope", s.url);
        move || match farlink::dns::http().get(&u).call() {
            Ok(r) => r.status().as_u16(),
            Err(ureq::Error::StatusCode(c)) => c,
            Err(e) => panic!("{e}"),
        }
    })
    .await;
    assert_eq!(status, 401);

    let mut conn = tokio::net::TcpStream::connect(&addr).await.unwrap();
    conn.write_all(
        format!(
            "GET /api/events?token={} HTTP/1.1\r\nHost: {addr}\r\nAccept: text/event-stream\r\n\r\n",
            s.admin
        )
        .as_bytes(),
    )
    .await
    .unwrap();
    let mut rd = tokio::io::BufReader::new(conn);
    assert_eq!(next_event(&mut rd, "connected").await, "0");

    // A viewer connects: 1; it leaves: 0 again.
    let (mut agent, id, secret) = fake_host(&s).await;
    let url = s.ws(&format!("/ws/view/{id}?token={}", s.admin));
    let viewer_task = tokio::spawn(async move { connect_async(url).await.unwrap().0 });
    let (_host, _) = accept_session(&s, &mut agent, &id, &secret).await;
    let mut viewer = viewer_task.await.unwrap();
    assert_eq!(next_event(&mut rd, "connected").await, "1");
    viewer.close(None).await.unwrap();
    assert_eq!(next_event(&mut rd, "connected").await, "0");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn people_reach_their_computers_only_while_an_administrator_lets_them() {
    let s = start_server().await;
    let (code, made) = post_json(
        &s,
        "/api/users",
        &s.admin,
        serde_json::json!({"name": "Anna", "login": "anna", "password": "anna-pass-1"}),
    )
    .await;
    assert_eq!(code, 200, "{made}");
    let uid = made["id"].as_str().unwrap().to_string();
    let enroll = made["install_url"]
        .as_str()
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap()
        .to_string();
    let (mut agent, pc, secret) = fake_host_with(&s, &enroll, "ANNA-PC").await;
    let anna = sign_in(&s, "anna", "anna-pass-1").await;

    // Signed in, her own computer, but nobody let her in: an empty list.
    let mine = overview_as(&s, &anna).await.unwrap();
    assert_eq!(mine.role, "user");
    assert!(mine.machines.is_empty(), "{:?}", mine.machines);
    assert!(mine.needs_access());
    assert_eq!((mine.access_until, mine.access_asked), (0, 0));
    // ...and nothing of it can be reached another way.
    assert!(
        connect_async(s.ws(&format!("/ws/view/{pc}?token={anna}")))
            .await
            .is_err()
    );
    assert_eq!(preview_status(&s, &pc, &anna).await, 403);
    assert_eq!(
        post_json(&s, &format!("/api/machines/{pc}/wake"), &anna, serde_json::json!({}))
            .await
            .0,
        403
    );
    // She can't let herself in.
    let mine_access = format!("/api/users/{uid}/access");
    assert_eq!(
        post_json(&s, &mine_access, &anna, serde_json::json!({"hours": 12}))
            .await
            .0,
        401
    );

    // She asks; the administrators see it.
    let (code, asked) = post_json(&s, "/api/access/ask", &anna, serde_json::json!({})).await;
    assert_eq!(code, 200, "{asked}");
    let at = asked["access_asked"].as_u64().unwrap();
    assert!(at > 0);
    assert_eq!(overview_as(&s, &anna).await.unwrap().access_asked, at);
    let o = s.overview().await;
    let u = o.users.iter().find(|u| u.id == uid).unwrap();
    assert_eq!((u.access_asked, u.access_until), (at, 0));
    assert_eq!(
        o.access_asked, 0,
        "an administrator's own overview has no request"
    );
    // Administrators don't ask; nobody signed in doesn't either.
    assert_eq!(
        post_json(&s, "/api/access/ask", &s.admin, serde_json::json!({}))
            .await
            .0,
        400
    );
    assert_eq!(
        post_json(&s, "/api/access/ask", "", serde_json::json!({}))
            .await
            .0,
        401
    );

    // Only 1, 3, 6 or 12 hours.
    for bad in [2, 24] {
        assert_eq!(
            post_json(&s, &mine_access, &s.admin, serde_json::json!({"hours": bad}))
                .await
                .0,
            400,
            "{bad} h"
        );
    }

    // An administrator lets her in for 1 hour: her computer is listed, she connects.
    let (code, given) =
        post_json(&s, &mine_access, &s.admin, serde_json::json!({"hours": 1})).await;
    assert_eq!(code, 200, "{given}");
    let until = given["access_until"].as_u64().unwrap();
    let now = farlink::util::now_secs();
    assert!(until > now + 3590 && until <= now + 3600, "{until} vs {now}");
    let mine = overview_as(&s, &anna).await.unwrap();
    assert!(!mine.needs_access());
    assert_eq!((mine.access_until, mine.access_asked), (until, 0));
    assert_eq!(mine.machines.len(), 1);
    assert_eq!(mine.machines[0].machine.id, pc);
    let url = s.ws(&format!("/ws/view/{pc}?token={anna}"));
    let viewer_task = tokio::spawn(async move { connect_async(url).await.unwrap().0 });
    let (_host, _) = accept_session(&s, &mut agent, &pc, &secret).await;
    let mut viewer = viewer_task.await.unwrap();

    // Taken away early: her open screen ends, the list is empty again.
    assert_eq!(
        post_json(&s, &mine_access, &s.admin, serde_json::json!({"hours": 0}))
            .await
            .0,
        200
    );
    let reason = loop {
        if let SessionMsg::Closed { reason } = next_json::<SessionMsg>(&mut viewer).await {
            break reason;
        }
    };
    assert_eq!(reason, farlink::server::ACCESS_ENDED);
    assert!(overview_as(&s, &anna).await.unwrap().machines.is_empty());

    // Let in again, then the window runs out: the housekeeping ends the session.
    post_json(&s, &mine_access, &s.admin, serde_json::json!({"hours": 12})).await;
    let url = s.ws(&format!("/ws/view/{pc}?token={anna}"));
    let viewer_task = tokio::spawn(async move { connect_async(url).await.unwrap().0 });
    let (_host2, _) = accept_session(&s, &mut agent, &pc, &secret).await;
    let mut viewer = viewer_task.await.unwrap();
    s.relay.with_store(|st| {
        st.users.get_mut(&uid).unwrap().access_until = farlink::util::now_secs() - 1;
    });
    farlink::server::kill_lost_access(&s.relay);
    let reason = loop {
        if let SessionMsg::Closed { reason } = next_json::<SessionMsg>(&mut viewer).await {
            break reason;
        }
    };
    assert_eq!(reason, farlink::server::ACCESS_ENDED);
    let mine = overview_as(&s, &anna).await.unwrap();
    assert!(mine.needs_access() && mine.machines.is_empty());

    // Everything is in the audit log.
    let (_, log, _) = get_as(&format!("{}/api/audit?q=access", s.url), &s.admin);
    let log = String::from_utf8_lossy(&log);
    for event in ["access_asked", "access_given", "access_taken"] {
        assert!(log.contains(event), "{event}: {log}");
    }
}

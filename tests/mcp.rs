//! The MCP server against a real relay: a real helper (shell, files,
//! screenshots), a scripted host (the input that arrives), a person refused,
//! sign-in, and the `farlink mcp` program itself over stdin/stdout.

use farlink::config::{HostConfig, ServerConfig};
use farlink::host::{HostOptions, run_agent};
use farlink::mcp::{Login, Mcp};
use farlink::proto::{AgentMsg, InputEvent, MouseButton, SessionMsg};
use farlink::server::{Relay, Shared};
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use std::time::Duration;
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;

struct TestServer {
    relay: Shared,
    url: String,
    password: String,
    admin: String,
    _dir: std::path::PathBuf,
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    tokio::task::spawn_blocking(f).await.unwrap()
}

async fn start_server() -> TestServer {
    let dir = farlink::util::unique_temp_dir("farlink-mcp-e2e");
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let cfg = ServerConfig {
        public_url: url.clone(),
        bind: listener.local_addr().unwrap().to_string(),
        data_dir: dir.clone(),
        releases_dir: dir.join("releases"),
        stun_port: 0, // relay only: simpler, and the same for every test
        extra_stun_servers: Vec::new(),
        ..Default::default()
    };
    let (relay, pw) = Relay::new(cfg).unwrap();
    let password = pw.unwrap();
    tokio::spawn(farlink::server::serve(relay.clone(), listener));
    let (u, p) = (url.clone(), password.clone());
    let admin = blocking(move || farlink::net::Api::login(&u, "", &p).unwrap()).await;
    TestServer {
        relay,
        url,
        password,
        admin,
        _dir: dir,
    }
}

impl TestServer {
    fn api(&self) -> farlink::net::Api {
        farlink::net::Api {
            server: self.url.clone(),
            token: self.admin.clone(),
        }
    }
    fn mcp(&self) -> Mcp {
        Mcp::new(self.api(), true, false)
    }
    async fn online(&self) -> Vec<String> {
        let api = self.api();
        let ov = blocking(move || api.overview().unwrap()).await;
        ov.machines
            .iter()
            .filter(|m| m.online)
            .map(|m| m.machine.id.clone())
            .collect()
    }
}

/// A real helper with the demo desktop (its shell and files are this computer's).
async fn real_helper(s: &TestServer) -> String {
    let dir = farlink::util::unique_temp_dir("farlink-mcp-host");
    let cfg = HostConfig {
        server_url: s.url.clone(),
        enroll_token: Some(s.relay.enroll_token()),
        machine_id: None,
        secret: None,
        install_id: None,
    };
    tokio::spawn(run_agent(
        dir.join("host.json"),
        cfg,
        HostOptions {
            demo: true,
            no_update: true,
        },
    ));
    for _ in 0..100 {
        if let Some(id) = s.online().await.into_iter().next() {
            return id;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("host never came online");
}

/// One tool call through the JSON-RPC front door: (text of the answer,
/// isError, the whole result).
fn call(m: &mut Mcp, tool: &str, args: Value) -> (String, bool, Value) {
    let req = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": tool, "arguments": args}});
    let r: Value = serde_json::from_str(&m.handle_line(&req.to_string()).unwrap()).unwrap();
    let result = r["result"].clone();
    let text: String = result["content"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|c| c["text"].as_str())
        .collect::<Vec<_>>()
        .join("\n");
    (text, result["isError"].as_bool().unwrap(), result)
}

fn ok(m: &mut Mcp, tool: &str, args: Value) -> String {
    let (t, err, _) = call(m, tool, args.clone());
    assert!(!err, "{tool} {args}: {t}");
    t
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn shell_files_and_screenshots_on_a_real_helper() {
    let s = start_server().await;
    let id = real_helper(&s).await;
    let mut m = s.mcp();
    let api = s.api();
    blocking(move || {
        let list = ok(&mut m, "list_computers", json!({}));
        assert!(
            list.contains(&format!("id: {id}")) && list.contains("online"),
            "{list}"
        );

        // Shell: output, exit code, standard input, the folder kept.
        let out = ok(
            &mut m,
            "run_command",
            json!({"computer": id, "command": "echo hi; echo oops >&2; exit 3"}),
        );
        // Standard output and error come on their own pipes: either may be first.
        let (output, tail) = out
            .split_once("[exit code 3]\n[folder: ")
            .unwrap_or_else(|| panic!("{out}"));
        let mut lines: Vec<&str> = output.lines().collect();
        lines.sort();
        assert_eq!(
            (lines, tail.is_empty()),
            (vec!["hi", "oops"], false),
            "{out}"
        );
        let out = ok(
            &mut m,
            "run_command",
            json!({"computer": id, "command": "tr a-z A-Z", "stdin": "abc\n"}),
        );
        assert!(out.starts_with("ABC\n"), "{out}");
        let out = ok(
            &mut m,
            "run_command",
            json!({"computer": id, "command": "cat"}),
        );
        assert!(
            out.starts_with("[exit code 0]\n[folder: "),
            "nobody types: cat ends at once: {out}"
        );
        let dir = farlink::util::unique_temp_dir("farlink-mcp-files")
            .canonicalize()
            .unwrap();
        let d = dir.display().to_string();
        ok(
            &mut m,
            "run_command",
            json!({"computer": id, "command": format!("cd '{d}'")}),
        );
        let out = ok(
            &mut m,
            "run_command",
            json!({"computer": id, "command": "pwd"}),
        );
        assert_eq!(out, format!("{d}\n[exit code 0]\n[folder: {d}]"));
        // The web admin's "Connected now" says it is an assistant.
        let sessions = api.overview().unwrap().sessions;
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0]["mcp"], true, "{sessions:?}");
        // Unused for a while: the connection closes, on the relay too…
        assert_eq!(m.close_idle(Duration::from_secs(3600)), 0, "just used");
        assert_eq!(m.close_idle(Duration::ZERO), 1);
        assert_eq!(m.open_sessions(), 0);
        let gone = (0..100).any(|_| {
            std::thread::sleep(Duration::from_millis(50));
            api.overview().unwrap().sessions.is_empty()
        });
        assert!(gone, "still in the relay's list");
        // …and the next command opens a new one, in the same folder.
        let out = ok(
            &mut m,
            "run_command",
            json!({"computer": id, "command": "pwd"}),
        );
        assert_eq!(out, format!("{d}\n[exit code 0]\n[folder: {d}]"));
        assert_eq!(m.open_sessions(), 1);
        // Too slow: stopped, and the next command still runs.
        let out = ok(
            &mut m,
            "run_command",
            json!({"computer": id, "command": "echo started; sleep 30", "timeout_secs": 1}),
        );
        assert!(out.contains("started\n[stopped after 1 s]"), "{out}");
        let out = ok(
            &mut m,
            "run_command",
            json!({"computer": id, "command": "echo again"}),
        );
        assert!(out.starts_with("again\n"), "{out}");

        // Files: write (never overwrites), read, list, new folder.
        let out = ok(
            &mut m,
            "write_file",
            json!({"computer": id, "folder": d, "name": "a.txt", "content": "first\nпривет\n"}),
        );
        assert_eq!(out, format!("Wrote {d}/a.txt"));
        let out = ok(
            &mut m,
            "write_file",
            json!({"computer": id, "folder": d, "name": "a.txt", "content": "second"}),
        );
        assert!(
            out.contains("a (2).txt") && out.contains("was there already"),
            "{out}"
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("a.txt")).unwrap(),
            "first\nпривет\n"
        );
        assert_eq!(
            ok(
                &mut m,
                "read_file",
                json!({"computer": id, "path": format!("{d}/a.txt")})
            ),
            "first\nпривет\n"
        );
        ok(
            &mut m,
            "make_folder",
            json!({"computer": id, "path": format!("{d}/sub")}),
        );
        assert!(dir.join("sub").is_dir());
        let (t, err, _) = call(
            &mut m,
            "make_folder",
            json!({"computer": id, "path": format!("{d}/a.txt/inside")}),
        );
        assert!(err, "{t}");
        let listing = ok(&mut m, "list_files", json!({"computer": id, "path": d}));
        assert!(
            listing.contains(&format!("Folder: {d}"))
                && listing.contains("a (2).txt")
                && listing.contains("[dir]  sub"),
            "{listing}"
        );
        let (t, err, _) = call(
            &mut m,
            "read_file",
            json!({"computer": id, "path": format!("{d}/missing.txt")}),
        );
        assert!(err && t.contains("does not exist"), "{t}");
        let (t, err, _) = call(
            &mut m,
            "read_file",
            json!({"computer": id, "path": format!("{d}/sub")}),
        );
        assert!(err && t.contains("folder"), "{t}");
        std::fs::write(dir.join("bin.dat"), [0xffu8, 0xfe, 0]).unwrap();
        let (t, err, _) = call(
            &mut m,
            "read_file",
            json!({"computer": id, "path": format!("{d}/bin.dat")}),
        );
        assert!(err && t.contains("not text"), "{t}");

        // Upload from "here" and download back.
        let here = farlink::util::unique_temp_dir("farlink-mcp-here");
        let data: Vec<u8> = (0..300_000u32).map(|i| (i % 251) as u8).collect();
        std::fs::write(here.join("big.bin"), &data).unwrap();
        let out = ok(
            &mut m,
            "upload_file",
            json!({"computer": id, "local_path": here.join("big.bin"), "folder": d}),
        );
        assert!(out.ends_with(&format!("{d}/big.bin")), "{out}");
        assert_eq!(std::fs::read(dir.join("big.bin")).unwrap(), data);
        // A local folder that isn't there yet is made.
        let back = here.join("back").join("deeper");
        let out = ok(
            &mut m,
            "download_file",
            json!({"computer": id, "path": format!("{d}/big.bin"), "local_folder": back}),
        );
        assert!(out.contains("300000 bytes"), "{out}");
        assert_eq!(std::fs::read(back.join("big.bin")).unwrap(), data);
        let (t, err, _) = call(
            &mut m,
            "upload_file",
            json!({"computer": id, "local_path": here.join("nope"), "folder": d}),
        );
        assert!(err && t.contains("not a file"), "{t}");

        // Bigger than one progress report: the answer says it all arrived.
        let large: Vec<u8> = (0..2_700_000u32).map(|i| (i % 241) as u8).collect();
        std::fs::write(here.join("large.bin"), &large).unwrap();
        let out = ok(
            &mut m,
            "upload_file",
            json!({"computer": id, "local_path": here.join("large.bin"), "folder": d}),
        );
        assert!(out.contains("2700000 bytes, all written there"), "{out}");
        assert_eq!(std::fs::read(dir.join("large.bin")).unwrap(), large);

        // Screenshots: scaled, and their size is what clicks are measured in.
        let (t, err, result) = call(
            &mut m,
            "screenshot",
            json!({"computer": id, "screen": 2, "max_size": 640}),
        );
        assert!(!err, "{t}");
        assert!(
            t.contains("screen 2 of 2 (1280×1024), picture 640×512"),
            "{t}"
        );
        let img = &result["content"][0];
        assert_eq!(img["mimeType"], "image/jpeg");
        let jpeg = farlink::util::base64_decode(img["data"].as_str().unwrap()).unwrap();
        let f = farlink::codec::decode_image(&jpeg).unwrap();
        assert_eq!((f.width, f.height), (640, 512));
        // Waiting until the screen is still: the demo screen only moves a
        // small progress bar, which does not count.
        let (t, err, result) = call(
            &mut m,
            "screenshot",
            json!({"computer": id, "wait_until_still": true}),
        );
        assert!(!err, "{t}");
        assert!(t.contains("The screen stopped changing after"), "{t}");
        assert_eq!(result["content"][0]["mimeType"], "image/jpeg");
        let (t, err, _) = call(&mut m, "screenshot", json!({"computer": id, "screen": 5}));
        assert!(err && t.contains("no screen 5"), "{t}");
        let (t, err, _) = call(&mut m, "screenshot", json!({"computer": "no-such-pc"}));
        assert!(err && t.contains("No computer"), "{t}");
    })
    .await;
}

/// A scripted host: registers, then hands over its session socket.
async fn fake_host(
    s: &TestServer,
) -> (
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    String,
    String,
) {
    let ws_url = |p: &str| farlink::util::ws_url(&s.url, p);
    let (mut ws, _) = connect_async(ws_url("/ws/agent")).await.unwrap();
    let reg = AgentMsg::Register {
        enroll_token: Some(s.relay.enroll_token()),
        machine_id: None,
        secret: None,
        hostname: "SRV2016".into(),
        os: "Windows Server 2016".into(),
        version: farlink::VERSION.into(),
        target: "x86_64-pc-windows-gnu".into(),
        monitors: farlink::desktop::TestPattern::dual().monitors,
        install_id: None,
    };
    ws.send(Message::Text(serde_json::to_string(&reg).unwrap().into()))
        .await
        .unwrap();
    loop {
        let Some(Ok(Message::Text(t))) = ws.next().await else {
            panic!("agent socket closed")
        };
        if let Ok(AgentMsg::Registered {
            machine_id, secret, ..
        }) = serde_json::from_str(&t)
        {
            return (ws, machine_id, secret);
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mouse_and_keys_arrive_where_the_screenshot_said() {
    let s = start_server().await;
    let (mut agent, id, secret) = fake_host(&s).await;
    let mut m = s.mcp();
    let mid = id.clone();
    let calls = tokio::task::spawn_blocking(move || {
        // No screenshot yet: coordinates are those of a default one (1600×900 → 1280×720).
        ok(
            &mut m,
            "click",
            json!({"computer": "SRV2016", "x": 639.5, "y": 359.5, "button": "right"}),
        );
        ok(
            &mut m,
            "press_keys",
            json!({"computer": mid, "keys": "ctrl+shift+escape ctrl+alt+del"}),
        );
        ok(
            &mut m,
            "type_text",
            json!({"computer": mid, "text": "hi\nthere"}),
        );
        ok(
            &mut m,
            "scroll",
            json!({"computer": mid, "screen": 2, "x": 0, "y": 0, "amount": -2}),
        );
        let (t, err, _) = call(
            &mut m,
            "press_keys",
            json!({"computer": mid, "keys": "ctrl+nope"}),
        );
        assert!(err && t.contains("Unknown key"), "{t}");
    });

    // The relay asks the host to open the session; it says hello.
    let session_id = loop {
        let Some(Ok(Message::Text(t))) = agent.next().await else {
            panic!("agent socket closed")
        };
        if let Ok(AgentMsg::OpenSession {
            session_id,
            view_only,
            ..
        }) = serde_json::from_str(&t)
        {
            assert!(!view_only, "a control session");
            break session_id;
        }
    };
    let url = farlink::util::ws_url(
        &s.url,
        &format!("/ws/host-session/{session_id}?machine={id}&secret={secret}"),
    );
    let (mut host, _) = connect_async(url).await.unwrap();
    let hello = SessionMsg::Hello {
        hostname: "SRV2016".into(),
        os: "Windows Server 2016".into(),
        version: farlink::VERSION.into(),
        monitors: farlink::desktop::TestPattern::dual().monitors,
        view_only: false,
        video: false,
        audio: false,
    };
    host.send(Message::Text(serde_json::to_string(&hello).unwrap().into()))
        .await
        .unwrap();

    let mut got = Vec::new();
    let mut watched = None;
    while got.len() < 16 {
        let msg = tokio::time::timeout(Duration::from_secs(10), host.next())
            .await
            .expect("input never came")
            .unwrap()
            .unwrap();
        let Message::Text(t) = msg else { continue };
        match serde_json::from_str::<SessionMsg>(&t) {
            Ok(SessionMsg::Input { event }) => got.push(event),
            Ok(SessionMsg::Watch { monitors }) => watched = Some(monitors),
            _ => {}
        }
    }
    calls.await.unwrap();
    assert_eq!(
        watched,
        Some(vec![]),
        "no screens captured for the assistant"
    );
    let InputEvent::MouseMove { mon: 0, x, y } = got[0] else {
        panic!("{got:?}")
    };
    assert!(
        (x - 0.5).abs() < 0.001 && (y - 0.5).abs() < 0.001,
        "{x} {y}"
    );
    assert!(matches!(
        got[1],
        InputEvent::MouseButton {
            mon: 0,
            button: MouseButton::Right,
            down: true,
            ..
        }
    ));
    assert!(matches!(
        got[2],
        InputEvent::MouseButton {
            button: MouseButton::Right,
            down: false,
            ..
        }
    ));
    let keys: Vec<(String, bool)> = got[3..9]
        .iter()
        .map(|e| match e {
            InputEvent::Key { key, down } => (key.clone(), *down),
            other => panic!("{other:?}"),
        })
        .collect();
    let k = |n: &str, d| (n.to_string(), d);
    assert_eq!(
        keys,
        [
            k("Control", true),
            k("Shift", true),
            k("Escape", true),
            k("Escape", false),
            k("Shift", false),
            k("Control", false)
        ]
    );
    assert_eq!(got[9], InputEvent::CtrlAltDel);
    assert_eq!(got[10], InputEvent::Text { text: "hi".into() });
    assert_eq!(
        got[11],
        InputEvent::Key {
            key: "Enter".into(),
            down: true
        }
    );
    assert_eq!(
        got[13],
        InputEvent::Text {
            text: "there".into()
        }
    );
    // Screen 2 is 1280×1024: a default screenshot of it is that big too.
    let InputEvent::MouseMove { mon: 1, x, y } = got[14] else {
        panic!("{got:?}")
    };
    assert!(
        (x - 0.5 / 1280.0).abs() < 1e-6 && (y - 0.5 / 1024.0).abs() < 1e-6,
        "{x} {y}"
    );
    assert_eq!(got[15], InputEvent::Scroll { dx: 0.0, dy: -2.0 });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn ups_status_and_self_test() {
    let s = start_server().await;
    let id = real_helper(&s).await;
    // The demo helper's UPS shows up within a moment.
    let mut m = s.mcp();
    let mut status = String::new();
    for _ in 0..100 {
        status = blocking({
            let mut m = s.mcp();
            move || ok(&mut m, "ups_status", json!({}))
        })
        .await;
        if status.contains("CyberPower CP1500PFCLCD") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(
        status.contains("CyberPower CP1500PFCLCD — battery healthy"),
        "{status}"
    );
    assert!(
        status.contains(
            "charge 100% · runtime about 26 min · load 25% · rated 900 W · self-test passed"
        ),
        "{status}"
    );

    // The self-test runs and its result comes back in the same call.
    let id2 = id.clone();
    let (text, m) = blocking(move || {
        let t = ok(&mut m, "ups_self_test", json!({ "computer": id2 }));
        (t, m)
    })
    .await;
    assert!(text.starts_with("UPS self-test of "), "{text}");
    assert!(
        text.contains(" finished.") && text.contains("self-test passed ("),
        "{text}"
    );
    drop(m);

    // A computer without a UPS: a clear refusal, not a hang.
    let (_agent, pc, _) = fake_host(&s).await;
    let mut m = s.mcp();
    let (text, err) = blocking(move || {
        let (t, e, _) = call(&mut m, "ups_self_test", json!({ "computer": pc }));
        (t, e)
    })
    .await;
    assert!(err && text.contains("reports no UPS"), "{text}");
    // Read-only MCP servers may look, not test.
    let mut look = Mcp::new(s.api(), true, true);
    let names: Vec<String> = look
        .tools()
        .iter()
        .map(|t| t["name"].as_str().unwrap().to_string())
        .collect();
    assert!(
        names.contains(&"ups_status".to_string()) && !names.contains(&"ups_self_test".to_string())
    );
    let (text, err) = blocking(move || {
        let (t, e, _) = call(&mut look, "ups_self_test", json!({ "computer": id }));
        (t, e)
    })
    .await;
    assert!(err && text.contains("read-only"), "{text}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn people_cannot_use_mcp() {
    let s = start_server().await;
    let (_agent, id, _secret) = fake_host(&s).await;
    let (base, admin) = (s.url.clone(), s.admin.clone());
    let id2 = id.clone();
    let token = blocking(move || {
        let id = id2;
        let anna: serde_json::Value = ureq::post(&format!("{base}/api/users"))
            .header("Authorization", &format!("Bearer {admin}"))
            .send_json(json!({"name": "Anna", "login": "anna", "password": "anna-pass-1"}))
            .unwrap()
            .body_mut()
            .read_json()
            .unwrap();
        // The computer is hers: what is refused below is MCP, not the computer.
        ureq::post(&format!("{base}/api/machines/{id}/users"))
            .header("Authorization", &format!("Bearer {admin}"))
            .send_json(json!({"users": [anna["id"]]}))
            .unwrap();
        // ...and she is let in right now.
        ureq::post(&format!("{base}/api/users/{}/access", anna["id"].as_str().unwrap()))
            .header("Authorization", &format!("Bearer {admin}"))
            .send_json(json!({"hours": 12}))
            .unwrap();
        let only_admins = farlink::server::MCP_ADMINS_ONLY;

        // `farlink mcp` itself says no, with a password or a saved sign-in.
        let login = Login {
            server: base.clone(),
            user: "anna".into(),
            password: Some("anna-pass-1".into()),
            token: None,
        };
        let err = Mcp::connect(login, false).err().unwrap().to_string();
        assert!(err.contains(only_admins), "{err}");
        let token = farlink::net::Api::login(&base, "anna", "anna-pass-1").unwrap();
        let login = Login {
            server: base.clone(),
            user: "anna".into(),
            password: None,
            token: Some(token.clone()),
        };
        let err = Mcp::connect(login, false).err().unwrap().to_string();
        assert!(err.contains(only_admins), "{err}");

        // The relay refuses whatever says it is `farlink mcp` with her sign-in.
        let no_errors = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .build()
            .new_agent();
        let mut r = no_errors
            .post(&format!("{base}/api/login"))
            .header(farlink::net::CLIENT_HEADER, "mcp")
            .send_json(json!({"username": "anna", "password": "anna-pass-1"}))
            .unwrap();
        assert_eq!(r.status().as_u16(), 403);
        let v: serde_json::Value = r.body_mut().read_json().unwrap();
        assert_eq!(v["error"], only_admins);
        let r = no_errors
            .get(&format!("{base}/api/overview"))
            .header("Authorization", &format!("Bearer {token}"))
            .header(farlink::net::CLIENT_HEADER, "mcp")
            .call()
            .unwrap();
        assert_eq!(r.status().as_u16(), 403);
        // The same sign-in in the app works as before.
        let r = no_errors
            .get(&format!("{base}/api/overview"))
            .header("Authorization", &format!("Bearer {token}"))
            .header(farlink::net::CLIENT_HEADER, "app")
            .call()
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);
        // The administrator through MCP still does.
        let r = no_errors
            .get(&format!("{base}/api/overview"))
            .header("Authorization", &format!("Bearer {admin}"))
            .header(farlink::net::CLIENT_HEADER, "mcp")
            .call()
            .unwrap();
        assert_eq!(r.status().as_u16(), 200);

        let mut api = farlink::net::Api {
            server: base.clone(),
            token: token.clone(),
        };
        assert!(
            api.audit(&Default::default(), 10).is_err(),
            "people can't read the audit log"
        );
        assert!(api.audit_files().is_err());
        api.token = String::new();

        // The real program starts (Claude Desktop sees it), then says why not.
        let app = farlink::util::unique_temp_dir("farlink-mcp-person");
        let mut p = McpProcess::start(
            &base,
            &app,
            &[
                ("FARLINK_PASSWORD", "anna-pass-1"),
                ("FARLINK_USER", "anna"),
            ],
        );
        p.initialize();
        let (err, text) = p.list_computers();
        assert!(err && text.contains(only_admins), "{text}");
        p.finish();

        let bad = Login {
            server: base,
            user: String::new(),
            password: Some("wrong".into()),
            token: None,
        };
        assert!(Mcp::connect(bad, false).is_err());
        token
    })
    .await;

    // A screen connection labelled MCP is refused; the same one from the app is not.
    let ws = s.url.replace("http://", "ws://");
    let refused = connect_async(format!(
        "{ws}/ws/view/{id}?token={token}&view_only=1&client=mcp"
    ))
    .await;
    match refused {
        Err(tokio_tungstenite::tungstenite::Error::Http(r)) => assert_eq!(r.status().as_u16(), 403),
        other => panic!("screen connection as MCP: {:?}", other.map(|_| ())),
    }
    assert!(
        connect_async(format!("{ws}/ws/view/{id}?token={token}&view_only=1"))
            .await
            .is_ok(),
        "her own computer from the app"
    );
}

/// What an assistant does on a real helper ends up in the relay's audit log,
/// which the administrator reads back through MCP (lines and files).
#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_audit_log_records_who_did_what() {
    let s = start_server().await;
    let id = real_helper(&s).await;
    let mut m = s.mcp();
    blocking(move || {
        let dir = farlink::util::unique_temp_dir("farlink-mcp-audit").canonicalize().unwrap();
        ok(&mut m, "run_command", json!({"computer": id, "command": "echo audit-marker; exit 4"}));
        let saved = ok(
            &mut m,
            "write_file",
            json!({"computer": id, "folder": dir.display().to_string(), "name": "note.txt", "content": "hello"}),
        );
        assert!(saved.contains("note.txt"), "{saved}");
        assert_eq!(m.close_idle(Duration::ZERO), 1);
        // The relay writes the end once the connection is gone.
        let mut log = String::new();
        for _ in 0..100 {
            log = ok(&mut m, "audit_log", json!({"computer": id}));
            if log.contains(r#""event":"disconnect""#) {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let lines: Vec<Value> = log
            .lines()
            .filter(|l| l.starts_with('{'))
            .map(|l| serde_json::from_str(l).unwrap())
            .collect();
        let find = |event: &str| {
            lines
                .iter()
                .find(|l| l["event"] == event)
                .unwrap_or_else(|| panic!("no {event} in {log}"))
                .clone()
        };
        let connect = find("connect");
        assert_eq!(connect["client"], "mcp", "{connect}");
        assert_eq!((connect["role"].as_str(), connect["user"].as_str()), (Some("admin"), Some("admin")));
        assert_eq!(connect["mode"], "control");
        assert_eq!(connect["ip"], "127.0.0.1");
        let session = connect["session"].clone();
        let command = find("command");
        assert_eq!(command["command"], "echo audit-marker; exit 4");
        assert_eq!(command["shell"], "sh");
        assert_eq!(find("command_done")["code"], 4);
        let upload = find("upload");
        assert_eq!(upload["path"], dir.join("note.txt").display().to_string(), "{upload}");
        assert_eq!(upload["size"], 5);
        assert!(find("disconnect")["secs"].is_u64());
        // Every line of the connection names it, the computer and who.
        for l in lines.iter().filter(|l| l["session"] == session) {
            assert_eq!((&l["machine"], &l["user"], &l["client"]), (&json!(id), &json!("admin"), &json!("mcp")), "{l}");
        }
        assert_eq!(lines.iter().filter(|l| l["session"] == session).count(), 5, "{log}");
        // The output itself is never kept.
        assert!(!log.contains("\"audit-marker\n"), "{log}");

        let found = ok(&mut m, "audit_log", json!({"search": "AUDIT-MARKER", "last_days": 1}));
        assert!(found.starts_with("1 line of the audit log"), "{found}");
        let (t, err, _) = call(&mut m, "audit_log", json!({"from": "30.11.2026"}));
        assert!(err && t.contains("2026-11-30"), "{t}");

        let into = dir.join("logs");
        let t = ok(&mut m, "download_audit_logs", json!({"local_folder": into.display().to_string()}));
        assert!(t.contains("zgrep"), "{t}");
        let today = farlink::audit::day_of(farlink::util::now_secs());
        let file = std::fs::read_to_string(into.join(format!("{today}.jsonl"))).unwrap();
        assert!(file.contains("audit-marker") && file.contains(r#""event":"sign_in""#), "{file}");
        let _ = std::fs::remove_dir_all(dir);
    })
    .await;
}

/// `stream_test` measures a real host through the relay with the asked
/// settings, saves every result, reads them back; the host reports how the
/// picture went to the audit log. Slow (~20 s) and drives the whole path,
/// so only on request (with the project owner's approval):
/// `cargo test --test mcp -- --ignored stream_tests`. Local relay on
/// 127.0.0.1 and the demo host only, never a real relay.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "slow end-to-end check of stream_test; run on request only"]
async fn stream_tests_measure_save_and_are_reported() {
    let s = start_server().await;
    let id = real_helper(&s).await;
    let mut m = s.mcp();
    let dir = farlink::util::unique_temp_dir("farlink-mcp-stream");
    m.stream_log = dir.join("stream-tests.jsonl");
    blocking(move || {
        let report = |t: &str| -> farlink::stream_test::Report {
            let json = t.split("Full report (JSON):\n").nth(1).expect(t);
            serde_json::from_str(json.trim()).unwrap()
        };
        let t = ok(&mut m, "stream_test", json!({"computer": id, "seconds": 5, "screens": [1], "note": "first"}));
        for part in ["Settings: video q60 100%", "Path: via relay", "Full screen probes", "Input → visible", "Sharpness screen 1", "Saved to"] {
            assert!(t.contains(part), "{part} in {t}");
        }
        let r = report(&t);
        assert_eq!(r.machine_id, id);
        assert_eq!(r.screens.len(), 1, "only the asked screen");
        assert!(r.host_video && r.host_version == farlink::VERSION, "{r:?}");
        assert!(r.first_picture_ms.is_some() && r.first_picture_kb > 0.0, "{r:?}");
        assert!(r.video.kb > 0.0, "video went out: {r:?}");
        assert!(!r.ping_ms.is_empty(), "the demo screen draws pings: {r:?}");
        assert!(r.refresh.iter().any(|p| p.full_ms.is_some() && p.kb > 0.0), "{r:?}");
        assert_eq!(r.sharpness.len(), 1, "{r:?}");
        assert!(r.capture_ms.is_some() && r.rtt_ms.is_some(), "the host's own times: {r:?}");
        assert_eq!(r.note, "first");
        assert!(!r.hints.is_empty());

        // Nothing visible, nothing probed: only watching.
        let t = ok(
            &mut m,
            "stream_test",
            json!({"computer": id, "seconds": 3, "preset": "fast", "latency_probe": false, "full_screen_probe": false, "sharpness": false, "relay_only": true}),
        );
        let quiet = report(&t);
        assert!(quiet.ping_ms.is_empty() && quiet.refresh.is_empty() && quiet.sharpness.is_empty(), "{quiet:?}");
        let q = quiet.quality.unwrap();
        assert_eq!((q.codec, q.scale_pct), (farlink::quality::Codec::Jpeg, 75));
        assert_eq!(quiet.jpeg.kb > 0.0 || quiet.first_picture_kb > 0.0, true);
        assert_eq!(quiet.screens.len(), 2, "every screen by default");

        let (t, err, _) = call(&mut m, "stream_test", json!({"computer": id, "preset": "turbo"}));
        assert!(err && t.contains("turbo"), "{t}");

        let log = ok(&mut m, "stream_test_log", json!({"computer": id}));
        let lines: Vec<_> = log.lines().collect();
        assert_eq!(lines.len(), 2, "{log}");
        assert!(lines[0].contains("video q60") && lines[0].ends_with("first"), "{log}");
        assert!(lines[1].contains("jpeg q50 75%"), "{log}");
        let newest = ok(&mut m, "stream_test_log", json!({"limit": 1, "full": true}));
        assert_eq!(serde_json::from_str::<farlink::stream_test::Report>(&newest).unwrap(), quiet);

        // The host told the relay how each session's picture went.
        let mut stream = Vec::new();
        for _ in 0..100 {
            let log = ok(&mut m, "audit_log", json!({"computer": id, "search": "\"event\":\"stream\""}));
            stream = log
                .lines()
                .filter(|l| l.starts_with('{'))
                .map(|l| serde_json::from_str::<Value>(l).unwrap())
                .collect();
            if stream.len() >= 2 {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        assert_eq!(stream.len(), 2, "{stream:?}");
        assert!(stream[0]["settings"].as_str().unwrap().starts_with("video q60"), "{stream:?}");
        assert!(stream[1]["settings"].as_str().unwrap().starts_with("jpeg q50"), "{stream:?}");
        for e in &stream {
            assert!(e["pictures"].as_u64().unwrap() >= 3 && e["kb"].as_u64().unwrap() > 0, "{e}");
            assert_eq!((&e["client"], &e["direct_pct"]), (&json!("mcp"), &json!(0)), "{e}");
            assert!(e["relay_why"].is_string(), "relay only: the host says why: {e}");
            assert!(e["capture_ms"].is_u64() && e["rtt_ms"].is_u64(), "{e}");
        }
        let _ = std::fs::remove_dir_all(dir);
    })
    .await;
}

/// The program itself: `farlink mcp` signs in from the environment and
/// answers on stdout, one message per line.
/// The real `farlink mcp` program on stdin/stdout, with only the sign-in
/// given in `env` (and the app settings in `viewer_dir`).
struct McpProcess {
    child: std::process::Child,
    stdin: std::process::ChildStdin,
    lines: std::io::Lines<std::io::BufReader<std::process::ChildStdout>>,
    next_id: u64,
}

impl McpProcess {
    fn start(server: &str, viewer_dir: &std::path::Path, env: &[(&str, &str)]) -> McpProcess {
        let mut cmd = std::process::Command::new(env!("CARGO_BIN_EXE_farlink"));
        cmd.args(["mcp", "--server", server])
            .env_remove("FARLINK_PASSWORD")
            .env_remove("FARLINK_TOKEN")
            .env_remove("FARLINK_USER")
            .env("FARLINK_VIEWER_DIR", viewer_dir)
            // Not this user's: the program removes a per-user copy it finds outdated.
            .env("XDG_DATA_HOME", viewer_dir.join("data"))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped());
        for (k, v) in env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn().unwrap();
        let stdin = child.stdin.take().unwrap();
        let lines = std::io::BufRead::lines(std::io::BufReader::new(child.stdout.take().unwrap()));
        McpProcess {
            child,
            stdin,
            lines,
            next_id: 0,
        }
    }

    fn ask(&mut self, method: &str, params: Value) -> Value {
        use std::io::Write;
        self.next_id += 1;
        let req = json!({"jsonrpc": "2.0", "id": self.next_id, "method": method, "params": params});
        writeln!(self.stdin, "{req}").unwrap();
        let reply: Value = serde_json::from_str(&self.lines.next().unwrap().unwrap()).unwrap();
        assert_eq!(reply["id"], self.next_id);
        reply
    }

    /// Answered at once: no sign-in on the way.
    fn initialize(&mut self) -> Value {
        let started = std::time::Instant::now();
        let reply = self.ask(
            "initialize",
            json!({"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": "test", "version": "1"}}),
        );
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "initialize waited"
        );
        reply
    }

    /// (is an error, text)
    fn list_computers(&mut self) -> (bool, String) {
        let r = self.ask(
            "tools/call",
            json!({"name": "list_computers", "arguments": {}}),
        );
        (
            r["result"]["isError"].as_bool().unwrap(),
            r["result"]["content"][0]["text"]
                .as_str()
                .unwrap()
                .to_string(),
        )
    }

    fn finish(self) {
        let McpProcess {
            mut child, stdin, ..
        } = self;
        drop(stdin);
        assert!(child.wait().unwrap().success(), "ends when stdin ends");
    }
}

/// A first tool call that can't sign in is not the end: signing in in the
/// app afterwards is enough, the next call uses it (no restart of Claude).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_sign_in_is_tried_again_on_the_next_call() {
    let s = start_server().await;
    let (_agent, _id, _secret) = fake_host(&s).await;
    let (url, admin) = (s.url.clone(), s.admin.clone());
    blocking(move || {
        let app = farlink::util::unique_temp_dir("farlink-mcp-retry");
        let mut p = McpProcess::start(&url, &app, &[]);
        p.initialize();
        let (err, text) = p.list_computers();
        assert!(err && text.contains("Not signed in"), "{text}");
        // Now the person signs in in the app (its saved settings).
        std::fs::write(
            app.join("viewer.json"),
            json!({"server_url": url, "admin_token": admin}).to_string(),
        )
        .unwrap();
        let (err, text) = p.list_computers();
        assert!(!err && text.contains("SRV2016"), "{text}");
        p.finish();
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn farlink_mcp_speaks_json_rpc_on_stdio() {
    use std::io::{BufRead, BufReader, Write};
    let s = start_server().await;
    let (_agent, _id, _secret) = fake_host(&s).await;
    let (url, password) = (s.url.clone(), s.password.clone());
    blocking(move || {
        let empty = farlink::util::unique_temp_dir("farlink-mcp-cfg");
        let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_farlink"))
            .args(["mcp", "--server", &url, "--read-only"])
            .env("FARLINK_PASSWORD", &password)
            .env("FARLINK_VIEWER_DIR", &empty)
            // Not this user's: the program removes a per-user copy it finds outdated.
            .env("XDG_DATA_HOME", empty.join("data"))
            .stdin(std::process::Stdio::piped())
            .stdout(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let mut stdin = child.stdin.take().unwrap();
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        // `before`: notifications sent ahead of the request (they get no answer).
        let mut ask = |before: &[&str], req: Value| -> Value {
            for n in before {
                writeln!(stdin, "{n}").unwrap();
            }
            writeln!(stdin, "{req}").unwrap();
            serde_json::from_str(&lines.next().unwrap().unwrap()).unwrap()
        };
        let init = ask(&[], json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"1"}}}));
        assert_eq!(init["result"]["serverInfo"]["version"], farlink::VERSION);
        let tools = ask(&[r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#], json!({"jsonrpc":"2.0","id":1,"method":"tools/list"}));
        let names: Vec<&str> = tools["result"]["tools"].as_array().unwrap().iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert!(names.contains(&"list_computers") && !names.contains(&"click") && !names.contains(&"run_command"), "read-only: {names:?}");
        let list = ask(&[], json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"list_computers","arguments":{}}}));
        assert_eq!(list["id"], 2);
        assert!(list["result"]["content"][0]["text"].as_str().unwrap().contains("SRV2016"), "{list}");
        drop(ask);
        drop(stdin);
        assert!(child.wait().unwrap().success(), "ends when stdin ends");

        // It answers the assistant at once and signs in on the first tool call:
        // with no sign-in, or a relay it can't reach, that call explains why.
        let mut p = McpProcess::start(&url, &empty, &[]);
        assert_eq!(p.initialize()["result"]["serverInfo"]["name"], "farlink");
        let (err, text) = p.list_computers();
        assert!(err && text.contains("FARLINK_PASSWORD"), "{text}");
        p.finish();
        let closed = {
            let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            format!("http://{}", l.local_addr().unwrap())
        };
        let mut p = McpProcess::start(&closed, &empty, &[("FARLINK_PASSWORD", "whatever")]);
        assert_eq!(p.initialize()["result"]["serverInfo"]["name"], "farlink");
        let (err, text) = p.list_computers();
        assert!(err && text.contains("Cannot sign in"), "{text}");
        p.finish();
    })
    .await;
}

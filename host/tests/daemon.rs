use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    fs,
    io::{BufRead, BufReader, Read, Write},
    net::Shutdown,
    os::unix::{
        fs::PermissionsExt,
        net::{UnixListener, UnixStream},
    },
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};
use xd_transport::{TlsReader, TlsSession, TlsWriter};

struct Daemon {
    root: PathBuf,
    socket: PathBuf,
    child: Child,
}
/// Where a daemon's stderr goes, so a failing test can show why it died.
fn ask_for_an_answer(socket: &Path) -> bool {
    let Ok(mut socket) = UnixStream::connect(socket) else {
        return false;
    };
    let mut line = String::new();
    socket
        .set_read_timeout(Some(Duration::from_secs(1)))
        .is_ok()
        && writeln!(socket, "{}", json!({"op":"ping"})).is_ok()
        && BufReader::new(&socket)
            .read_line(&mut line)
            .is_ok_and(|read| read > 0)
}
fn daemon_log(root: &Path) -> Stdio {
    fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(root.join("daemon-stderr.log"))
        .unwrap()
        .into()
}
impl Daemon {
    fn start() -> Self {
        Self::start_with_discovery(false)
    }
    fn start_with_discovery(discover: bool) -> Self {
        let root = std::env::temp_dir().join(format!("xd-daemon-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let fake = root.join("codex");
        fs::write(&fake, r#"#!/usr/bin/env python3
import sys, json, time, pathlib, os
if sys.argv[1:] == ['login', 'status']:
    signed_in = pathlib.Path(os.environ.get('CODEX_HOME', '/nonexistent'), 'signed-in').exists()
    print('Logged in using existing CLI login' if signed_in else 'Not logged in')
    sys.exit(0 if signed_in else 1)
if sys.argv[1:2] == ['exec']:
    with pathlib.Path(__file__).with_suffix('.titles').open('a') as log:
        log.write(json.dumps(sys.argv) + '\n')
    print(json.dumps({'type':'thread.started','thread_id':'title-thread'}), flush=True)
    print(json.dumps({'type':'item.completed','item':{'id':'item','type':'agent_message','text':json.dumps({'title':'Generated title'})}}), flush=True)
    print(json.dumps({'type':'turn.completed','usage':{}}), flush=True)
    sys.exit(0)
for line in sys.stdin:
    frame = json.loads(line)
    with pathlib.Path(__file__).with_suffix('.requests').open('a') as log:
        log.write(json.dumps({'pid': os.getpid(), 'argv': sys.argv, 'home': os.environ.get('CODEX_HOME'), 'frame': frame}) + '\n')
    method = frame.get('method')
    if method == 'initialize': print(json.dumps({'id':1,'result':{}}), flush=True)
    elif method == 'model/list':
        time.sleep(0.3)
        print(json.dumps({'id':2,'result':{'data':[{'model':'cli-default','isDefault':True,'defaultReasoningEffort':'low'},{'model':'gpt-5.5','defaultReasoningEffort':'medium'}]}}), flush=True)
    elif method == 'account/rateLimits/read':
        # Each reading finds five more points of the 5-hour limit used.
        counter = pathlib.Path(__file__).with_suffix('.usage')
        used = int(counter.read_text()) + 5 if counter.exists() else 10
        counter.write_text(str(used))
        print(json.dumps({'id':frame['id'],'result':{'rateLimits':{'primary':{'usedPercent':used,'windowDurationMins':300,'resetsAt':4102444800}}}}), flush=True)
    elif method == 'account/read': print(json.dumps({'id':frame['id'],'result':{'account':{'email':'fixture@example.com','planType':'pro'}}}), flush=True)
    elif method in ('thread/start','thread/resume'): print(json.dumps({'id':2,'result':{'thread':{'id':'thread-test'}}}), flush=True)
    elif method == 'turn/start':
        print(json.dumps({'id':3,'result':{'turn':{'id':'turn-test'}}}), flush=True)
        prompt = frame['params']['input'][0]['text']
        if prompt == 'approval':
            print(json.dumps({'id':41,'method':'item/commandExecution/requestApproval','params':{'threadId':'thread-test','turnId':'turn-test','itemId':'cmd','command':'echo approved'}}), flush=True)
        elif prompt == 'mixed':
            print(json.dumps({'method':'item/agentMessage/delta','params':{'threadId':'thread-test','itemId':'msg-before','delta':'before tool'}}), flush=True)
            print(json.dumps({'method':'item/completed','params':{'threadId':'thread-test','item':{'type':'commandExecution','id':'cmd','command':'echo done','aggregatedOutput':'done'}}}), flush=True)
            print(json.dumps({'method':'item/agentMessage/delta','params':{'threadId':'thread-test','itemId':'msg-after','delta':'after tool'}}), flush=True)
            print(json.dumps({'id':42,'method':'item/commandExecution/requestApproval','params':{'threadId':'thread-test','turnId':'turn-test','itemId':'finish','command':'finish mixed turn'}}), flush=True)
        elif prompt == 'forever':
            time.sleep(30)
        elif prompt == 'wait':
            time.sleep(0.6)
            print(json.dumps({'method':'item/agentMessage/delta','params':{'threadId':'thread-test','itemId':'msg','delta':'survived disconnect'}}), flush=True)
            print(json.dumps({'method':'turn/completed','params':{'threadId':'thread-test','turn':{'status':'completed'}}}), flush=True)
        else:
            print(json.dumps({'method':'item/agentMessage/delta','params':{'threadId':'thread-test','itemId':'msg','delta':'hello'}}), flush=True)
            print(json.dumps({'method':'turn/completed','params':{'threadId':'thread-test','turn':{'status':'completed'}}}), flush=True)
    elif frame.get('id') == 42 and 'result' in frame:
        print(json.dumps({'method':'turn/completed','params':{'threadId':'thread-test','turn':{'status':'completed'}}}), flush=True)
    elif frame.get('id') == 41 and 'result' in frame:
        print(json.dumps({'method':'item/agentMessage/delta','params':{'threadId':'thread-test','itemId':'msg','delta':'approved'}}), flush=True)
        print(json.dumps({'method':'turn/completed','params':{'threadId':'thread-test','turn':{'status':'completed'}}}), flush=True)
"#).unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o700)).unwrap();
        let mut command = Command::new(env!("CARGO_BIN_EXE_xd-host"));
        command.env("XD_DISABLE_AUTO_UPDATE", "1");
        command
            .args(["daemon", "--data"])
            .arg(&root)
            .env("HOME", &root)
            .env("SHELL", "/bin/sh");
        if discover {
            let shell = root.join("login-shell");
            fs::create_dir(root.join("cli-config")).unwrap();
            fs::write(root.join("cli-config/signed-in"), "fixture").unwrap();
            fs::write(&shell, format!("#!/bin/sh\nexport PATH='{}':\"$PATH\"\nexport CODEX_HOME='{}/cli-config'\nexec /bin/sh -c \"$2\"\n", root.display(), root.display())).unwrap();
            fs::set_permissions(&shell, fs::Permissions::from_mode(0o700)).unwrap();
            command
                .env_remove("XD_CODEX_EXECUTABLE")
                .env_remove("CODEX_HOME")
                .env("SHELL", shell);
        } else {
            command.env("XD_CODEX_EXECUTABLE", &fake);
        }
        let child = command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(daemon_log(&root))
            .spawn()
            .unwrap();
        let database = fs::canonicalize(&root).unwrap().join("chats.db");
        let hash = format!(
            "{:x}",
            Sha256::digest(database.as_os_str().as_encoded_bytes())
        );
        let socket = PathBuf::from(format!(
            "/tmp/xd-{}/daemon-{}.sock",
            unsafe { libc::geteuid() },
            &hash[..24]
        ));
        let daemon = Self {
            root,
            socket,
            child,
        };
        daemon.wait_until_serving();
        daemon
    }
    /// Starts a new daemon on the same data after this one was stopped.
    fn restart(&mut self) {
        self.child = Command::new(env!("CARGO_BIN_EXE_xd-host"))
            .env("XD_DISABLE_AUTO_UPDATE", "1")
            .args(["daemon", "--data"])
            .arg(&self.root)
            .env("XD_CODEX_EXECUTABLE", self.root.join("codex"))
            .env("HOME", &self.root)
            .env("SHELL", "/bin/sh")
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(daemon_log(&self.root))
            .spawn()
            .unwrap();
        self.wait_until_serving();
    }
    /// Only an answer proves this daemon is up. The socket file appears before
    /// it can be connected to, and a socket that accepts may still belong to the
    /// previous daemon, through a child of it that is yet to reach `exec`.
    #[track_caller]
    fn wait_until_serving(&self) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while !self.answers() {
            assert!(Instant::now() < deadline, "daemon did not start serving");
            thread::sleep(Duration::from_millis(10));
        }
    }
    fn answers(&self) -> bool {
        // Connecting can block, which must not outlast the caller's deadline.
        let socket = self.socket.clone();
        let (answered, answer) = std::sync::mpsc::channel();
        thread::spawn(move || {
            let _ = answered.send(ask_for_an_answer(&socket));
        });
        answer.recv_timeout(Duration::from_secs(1)).unwrap_or(false)
    }
    fn client(&self) -> Client<UnixStream, UnixStream> {
        let socket = UnixStream::connect(&self.socket).unwrap();
        socket
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        Client {
            reader: BufReader::new(socket.try_clone().unwrap()),
            writer: socket,
            next: 1,
        }
    }
    fn remote(
        &self,
        listener: &Value,
        pin: Option<&str>,
    ) -> (Client<TlsReader, TlsWriter>, TlsSession) {
        let (mut reader, writer, session) = xd_transport::connect(
            "127.0.0.1",
            listener["port"].as_u64().unwrap() as u16,
            pin.unwrap_or(listener["fingerprint"].as_str().unwrap()),
        )
        .unwrap();
        reader.set_timeout(Some(Duration::from_secs(5)));
        (
            Client {
                reader: BufReader::new(reader),
                writer,
                next: 1,
            },
            session,
        )
    }
    fn chat(&self, client: &mut Client<UnixStream, UnixStream>) -> String {
        let folder = client.call(json!({"op":"new-folder", "name":"Project"}));
        assert_eq!(folder["ok"], true, "{folder}");
        let chat = client.call(json!({"op":"new-chat", "folder":folder["id"], "backend":"codex"}));
        assert_eq!(chat["ok"], true, "{chat}");
        chat["id"].as_str().unwrap().to_owned()
    }
}
impl Drop for Daemon {
    fn drop(&mut self) {
        if thread::panicking() {
            eprintln!("daemon exit status: {:?}", self.child.try_wait());
            eprintln!(
                "daemon stderr:\n{}",
                fs::read_to_string(self.root.join("daemon-stderr.log")).unwrap_or_default()
            );
            if let Ok(log) = fs::read_to_string(self.root.join("daemon.log")) {
                eprintln!("autostart daemon stderr:\n{log}");
            }
        }
        if let Ok(mut stream) = UnixStream::connect(&self.socket) {
            let _ = stream.write_all(b"{\"op\":\"daemon-stop\"}\n");
            let deadline = Instant::now() + Duration::from_secs(2);
            while self.socket.exists() && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(10));
            }
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_file(&self.socket);
        let _ = fs::remove_dir_all(&self.root);
    }
}
struct Client<R, W> {
    reader: BufReader<R>,
    writer: W,
    next: u64,
}
impl<R: Read, W: Write> Client<R, W> {
    #[track_caller]
    fn call(&mut self, mut request: Value) -> Value {
        let id = self.next;
        self.next += 1;
        request["_xd_request"] = json!(id);
        writeln!(self.writer, "{request}").unwrap();
        self.writer.flush().unwrap();
        loop {
            let frame = self.frame();
            if frame["_xd_request"] == id {
                return frame;
            }
        }
    }
    /// Wait for observable host state instead of assuming a process scheduling delay.
    #[track_caller]
    fn wait_for(&mut self, request: Value, ready: impl Fn(&Value) -> bool) -> Value {
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            let reply = self.call(request.clone());
            if ready(&reply) {
                return reply;
            }
            assert!(
                Instant::now() < deadline,
                "state did not become ready: {reply}"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }
    #[track_caller]
    fn frame(&mut self) -> Value {
        let mut line = String::new();
        assert!(
            self.reader.read_line(&mut line).unwrap() > 0,
            "daemon disconnected"
        );
        serde_json::from_str(&line).unwrap()
    }
    #[track_caller]
    fn event(&mut self, name: &str) -> Value {
        loop {
            let frame = self.frame();
            if frame["event"] == name {
                return frame;
            }
        }
    }
}

#[test]
fn one_daemon_shares_local_and_paired_sessions_and_revokes_immediately() {
    let daemon = Daemon::start();
    let mut local = daemon.client();
    let info = local.call(json!({"op":"daemon-info"}));
    assert_eq!(info["pid"], daemon.child.id());
    let chat = daemon.chat(&mut local);
    assert_eq!(
        local.call(json!({"op":"chat", "chat":chat}))["session_mode"],
        "chat"
    );
    let pairing = local.call(json!({"op":"peer-pairing", "bind":"127.0.0.1", "port":0}));
    assert_eq!(pairing["ok"], true, "{pairing}");
    assert!(
        xd_transport::connect(
            "127.0.0.1",
            pairing["port"].as_u64().unwrap() as u16,
            &"00".repeat(32)
        )
        .is_err()
    );
    let (mut remote, session) = daemon.remote(&pairing, None);
    assert_eq!(remote.call(json!({"op":"tree"}))["ok"], false);
    let paired = remote.call(json!({"op":"pair", "code":pairing["code"], "name":"Test device"}));
    assert_eq!(paired["ok"], true, "{paired}");
    assert_eq!(remote.call(json!({"op":"tree"}))["chats"][0]["id"], chat);
    assert_eq!(remote.call(json!({"op":"devices"}))["ok"], false);
    assert_eq!(remote.call(json!({"op":"daemon-stop"}))["ok"], false);
    drop(remote);
    drop(session);
    let (mut resumed, _session) = daemon.remote(&pairing, None);
    assert_eq!(
        resumed.call(json!({"op":"hello", "token":paired["token"]}))["ok"],
        true
    );
    let (mut replay, _replay_session) = daemon.remote(&pairing, None);
    assert_eq!(
        replay.call(json!({"op":"pair", "code":pairing["code"], "name":"Replay"}))["ok"],
        false
    );
    let devices = local.call(json!({"op":"devices"}));
    assert_eq!(devices["devices"][0]["connected"], true);
    assert_eq!(
        local.call(json!({"op":"revoke-device", "device":devices["devices"][0]["id"]}))["ok"],
        true
    );
    let mut line = String::new();
    assert_eq!(resumed.reader.read_line(&mut line).unwrap(), 0);
}

#[test]
fn reports_assistant_updates_and_refuses_unknown_requests() {
    let daemon = Daemon::start();
    let mut client = daemon.client();
    let reply = client.call(json!({"op":"agent-cli-updates"}));
    assert_eq!(reply["ok"], true, "{reply}");
    let providers = reply["providers"].as_array().unwrap();
    assert_eq!(providers.len(), 2);
    assert!(
        providers
            .iter()
            .all(|provider| { provider["state"] == "idle" && provider["available"] == false })
    );
    let refused =
        client.call(json!({"op":"agent-cli-updates", "action":"install", "provider":"jcode"}));
    assert_eq!(refused["ok"], false, "{refused}");
    let refused = client.call(json!({"op":"agent-cli-updates", "action":"nope"}));
    assert_eq!(refused["ok"], false, "{refused}");
}

#[test]
fn a_client_that_leaves_at_once_does_not_stop_the_daemon() {
    let daemon = Daemon::start();
    for _ in 0..20 {
        drop(UnixStream::connect(&daemon.socket).unwrap());
    }
    // Long enough for the accept loop to reach every closed connection.
    thread::sleep(Duration::from_millis(200));
    let reply = daemon.client().call(json!({"op":"ping"}));
    assert_eq!(reply["ok"], true, "{reply}");
}

#[test]
fn a_cut_short_turn_can_be_resumed_exactly_once() {
    let mut daemon = Daemon::start();
    let mut client = daemon.client();
    let chat = daemon.chat(&mut client);
    let resumable = |client: &mut Client<UnixStream, UnixStream>| {
        client.call(json!({"op":"chat", "chat":chat}))["resumable"] == true
    };
    let continues = |client: &mut Client<UnixStream, UnixStream>| {
        client.call(json!({"op":"messages", "chat":chat}))["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| {
                message["role"] == "user" && message["content"] == "Continue where you left off."
            })
            .count()
    };
    let idle = |client: &mut Client<UnixStream, UnixStream>| {
        client.wait_for(json!({"op":"chat", "chat":chat}), |reply| {
            reply["working"] == false
        });
    };

    // A turn that ran to its end has nothing to resume.
    let reply = client.call(json!({"op":"send", "chat":chat, "text":"hello"}));
    assert_eq!(reply["ok"], true, "{reply}");
    idle(&mut client);
    assert!(!resumable(&mut client));
    let refused = client.call(json!({"op":"resume-turn", "chat":chat}));
    assert_eq!(refused["ok"], false, "{refused}");

    // Stop offers it, and a running turn does not.
    let reply = client.call(json!({"op":"send", "chat":chat, "text":"forever"}));
    assert_eq!(reply["ok"], true, "{reply}");
    assert!(!resumable(&mut client));
    assert_eq!(client.call(json!({"op":"cancel", "chat":chat}))["ok"], true);
    idle(&mut client);
    assert!(resumable(&mut client));

    // Resuming spends the offer, so a second client pressing it adds nothing.
    let reply = client.call(json!({"op":"resume-turn", "chat":chat}));
    assert_eq!(reply["queued"], false, "{reply}");
    let refused = client.call(json!({"op":"resume-turn", "chat":chat}));
    assert_eq!(refused["ok"], false, "{refused}");
    assert_eq!(continues(&mut client), 1);
    idle(&mut client);
    assert!(!resumable(&mut client));
    assert_eq!(continues(&mut client), 1);

    // A crash offers it too, and the offer survives the restart.
    let reply = client.call(json!({"op":"send", "chat":chat, "text":"forever"}));
    assert_eq!(reply["ok"], true, "{reply}");
    drop(client);
    daemon.child.kill().unwrap();
    daemon.child.wait().unwrap();
    daemon.restart();
    let mut client = daemon.client();
    idle(&mut client);
    assert!(resumable(&mut client));
    // Typing a message instead moves the chat on.
    let reply = client.call(json!({"op":"send", "chat":chat, "text":"hello"}));
    assert_eq!(reply["ok"], true, "{reply}");
    assert!(!resumable(&mut client));
    idle(&mut client);
    assert!(!resumable(&mut client));
}

#[test]
fn pausing_all_holds_working_chats_until_they_resume() {
    let daemon = Daemon::start();
    let mut client = daemon.client();
    let folder = client.call(json!({"op":"new-folder", "name":"Project"}));
    assert_eq!(folder["ok"], true, "{folder}");
    let mut new_chat = || {
        let chat = client.call(json!({"op":"new-chat", "folder":folder["id"], "backend":"codex"}));
        assert_eq!(chat["ok"], true, "{chat}");
        chat["id"].as_str().unwrap().to_owned()
    };
    let busy = new_chat();
    let idle_chat = new_chat();
    let user_messages = |client: &mut Client<UnixStream, UnixStream>, text: &str| {
        client.call(json!({"op":"messages", "chat":busy}))["messages"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|message| message["role"] == "user" && message["content"] == text)
            .count()
    };
    let paused_in_tree = |client: &mut Client<UnixStream, UnixStream>| {
        let tree = client.call(json!({"op":"tree"}));
        assert_eq!(tree["pause_all"], true, "{tree}");
        tree["chats"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|chat| chat["paused"] == true)
            .map(|chat| chat["id"].as_str().unwrap().to_owned())
            .collect::<Vec<_>>()
    };

    // Nothing at work, nothing to pause.
    let reply = client.call(json!({"op":"pause-all"}));
    assert_eq!(reply["paused"], json!([]), "{reply}");

    let reply = client.call(json!({"op":"send", "chat":busy, "text":"forever"}));
    assert_eq!(reply["ok"], true, "{reply}");
    let reply = client.call(json!({"op":"send", "chat":busy, "text":"later"}));
    assert_eq!(reply["queued"], true, "{reply}");

    let reply = client.call(json!({"op":"pause-all"}));
    assert_eq!(reply["paused"], json!([busy]), "{reply}");
    // The stopped turn does not hand over to the queue while paused.
    let chat = client.wait_for(json!({"op":"chat", "chat":busy}), |reply| {
        reply["working"] == false
    });
    assert_eq!(chat["queue"], json!(["later"]), "{chat}");
    assert_eq!(chat["resumable"], true, "{chat}");
    assert_eq!(paused_in_tree(&mut client), vec![busy.clone()]);
    assert_eq!(user_messages(&mut client, "later"), 0);
    // Pausing again finds nothing more to do.
    let reply = client.call(json!({"op":"pause-all"}));
    assert_eq!(reply["paused"], json!([]), "{reply}");

    // Resuming continues the turn, then the queue runs after it.
    let reply = client.call(json!({"op":"resume-all"}));
    assert_eq!(reply["resumed"], json!([busy]), "{reply}");
    assert!(paused_in_tree(&mut client).is_empty());
    client.wait_for(json!({"op":"chat", "chat":busy}), |reply| {
        reply["working"] == false && reply["queue"] == json!([])
    });
    assert_eq!(
        user_messages(&mut client, "Continue where you left off."),
        1
    );
    assert_eq!(user_messages(&mut client, "later"), 1);
    let reply = client.call(json!({"op":"resume-all"}));
    assert_eq!(reply["resumed"], json!([]), "{reply}");
    let untouched = client.call(json!({"op":"messages", "chat":idle_chat}));
    assert_eq!(untouched["messages"], json!([]), "{untouched}");

    // Writing to a paused chat picks it up without resuming the others.
    let reply = client.call(json!({"op":"send", "chat":busy, "text":"forever"}));
    assert_eq!(reply["ok"], true, "{reply}");
    let reply = client.call(json!({"op":"send", "chat":idle_chat, "text":"forever"}));
    assert_eq!(reply["ok"], true, "{reply}");
    let reply = client.call(json!({"op":"pause-all"}));
    assert_eq!(reply["paused"].as_array().unwrap().len(), 2, "{reply}");
    for chat in [&busy, &idle_chat] {
        client.wait_for(json!({"op":"chat", "chat":chat}), |reply| {
            reply["working"] == false
        });
    }
    let reply = client.call(json!({"op":"send", "chat":busy, "text":"hello"}));
    assert_eq!(reply["queued"], false, "{reply}");
    assert_eq!(paused_in_tree(&mut client), vec![idle_chat.clone()]);
    client.wait_for(json!({"op":"chat", "chat":busy}), |reply| {
        reply["working"] == false
    });
    let reply = client.call(json!({"op":"resume-all"}));
    assert_eq!(reply["resumed"], json!([idle_chat]), "{reply}");
    client.wait_for(json!({"op":"chat", "chat":idle_chat}), |reply| {
        reply["working"] == false
    });

    // Steering a paused chat's queued message runs it, and only that chat.
    let reply = client.call(json!({"op":"send", "chat":busy, "text":"forever"}));
    assert_eq!(reply["ok"], true, "{reply}");
    let reply = client.call(json!({"op":"send", "chat":busy, "text":"steered"}));
    assert_eq!(reply["queued"], true, "{reply}");
    let reply = client.call(json!({"op":"send", "chat":idle_chat, "text":"forever"}));
    assert_eq!(reply["ok"], true, "{reply}");
    let reply = client.call(json!({"op":"send", "chat":idle_chat, "text":"held"}));
    assert_eq!(reply["queued"], true, "{reply}");
    let reply = client.call(json!({"op":"pause-all"}));
    assert_eq!(reply["paused"].as_array().unwrap().len(), 2, "{reply}");
    let chat = client.wait_for(json!({"op":"chat", "chat":busy}), |reply| {
        reply["working"] == false
    });
    assert_eq!(chat["queue"], json!(["steered"]), "{chat}");
    let reply = client.call(
        json!({"op":"steer-queue", "chat":busy, "index":0, "text":"steered", "queue_revision":chat["queue_revision"]}),
    );
    assert_eq!(reply["ok"], true, "{reply}");
    client.wait_for(json!({"op":"chat", "chat":busy}), |reply| {
        reply["working"] == false && reply["queue"] == json!([])
    });
    assert_eq!(user_messages(&mut client, "steered"), 1);
    assert_eq!(paused_in_tree(&mut client), vec![idle_chat.clone()]);

    // An agent that fails to start leaves the chat paused, its queue waiting.
    let agent = daemon.root.join("codex");
    let hidden = daemon.root.join("codex.hidden");
    fs::rename(&agent, &hidden).unwrap();
    let reply = client.call(json!({"op":"resume-all"}));
    assert_eq!(reply["resumed"], json!([]), "{reply}");
    assert_eq!(paused_in_tree(&mut client), vec![idle_chat.clone()]);
    let chat = client.call(json!({"op":"chat", "chat":idle_chat}));
    assert_eq!(chat["working"], false, "{chat}");
    assert_eq!(chat["resumable"], true, "{chat}");
    assert_eq!(chat["queue"], json!(["held"]), "{chat}");
    fs::rename(&hidden, &agent).unwrap();
    let reply = client.call(json!({"op":"resume-all"}));
    assert_eq!(reply["resumed"], json!([idle_chat]), "{reply}");
    client.wait_for(json!({"op":"chat", "chat":idle_chat}), |reply| {
        reply["working"] == false && reply["queue"] == json!([])
    });
    assert!(paused_in_tree(&mut client).is_empty());

    // Steering a paused chat whose agent fails to start keeps it paused.
    let reply = client.call(json!({"op":"send", "chat":busy, "text":"forever"}));
    assert_eq!(reply["ok"], true, "{reply}");
    for text in ["first held", "second held"] {
        let reply = client.call(json!({"op":"send", "chat":busy, "text":text}));
        assert_eq!(reply["queued"], true, "{reply}");
    }
    let reply = client.call(json!({"op":"pause-all"}));
    assert_eq!(reply["paused"], json!([busy]), "{reply}");
    let chat = client.wait_for(json!({"op":"chat", "chat":busy}), |reply| {
        reply["working"] == false
    });
    fs::rename(&agent, &hidden).unwrap();
    let reply = client.call(
        json!({"op":"steer-queue", "chat":busy, "index":0, "text":"first held", "queue_revision":chat["queue_revision"]}),
    );
    assert_eq!(reply["ok"], false, "{reply}");
    fs::rename(&hidden, &agent).unwrap();
    assert_eq!(paused_in_tree(&mut client), vec![busy.clone()]);
    let chat = client.call(json!({"op":"chat", "chat":busy}));
    assert_eq!(chat["resumable"], true, "{chat}");
    assert_eq!(chat["queue"], json!(["second held"]), "{chat}");
    let reply = client.call(json!({"op":"resume-all"}));
    assert_eq!(reply["resumed"], json!([busy]), "{reply}");
    client.wait_for(json!({"op":"chat", "chat":busy}), |reply| {
        reply["working"] == false && reply["queue"] == json!([])
    });
    assert_eq!(user_messages(&mut client, "second held"), 1);

    // Resuming while the pause is still stopping the turn: however the two
    // meet, the queue runs and nothing stays paused.
    for round in 0..5 {
        let after = format!("after {round}");
        let reply = client.call(json!({"op":"send", "chat":busy, "text":"forever"}));
        assert_eq!(reply["ok"], true, "{reply}");
        let reply = client.call(json!({"op":"send", "chat":busy, "text":after}));
        assert_eq!(reply["queued"], true, "{reply}");
        let reply = client.call(json!({"op":"pause-all"}));
        assert_eq!(reply["paused"], json!([busy]), "{reply}");
        let reply = client.call(json!({"op":"resume-all"}));
        assert_eq!(reply["resumed"], json!([busy]), "{reply}");
        client.wait_for(json!({"op":"chat", "chat":busy}), |reply| {
            reply["working"] == false && reply["queue"] == json!([])
        });
        assert_eq!(user_messages(&mut client, &after), 1);
        assert!(paused_in_tree(&mut client).is_empty());
    }
}

#[test]
fn a_chat_stops_at_its_quota_until_the_user_gives_it_a_new_one() {
    let daemon = Daemon::start_with_discovery(true);
    let mut client = daemon.client();
    let folder = client.call(json!({"op":"new-folder", "name":"Project"}));
    assert_eq!(folder["ok"], true, "{folder}");
    let chat = client.call(json!({"op":"new-chat", "folder":folder["id"], "backend":"codex"}));
    assert_eq!(chat["ok"], true, "{chat}");
    let chat = chat["id"].as_str().unwrap().to_owned();
    let readings = || {
        fs::read_to_string(daemon.root.join("codex.usage"))
            .ok()
            .and_then(|used| used.trim().parse::<i64>().ok())
    };
    assert_eq!(client.call(json!({"op":"tree"}))["chat_quotas"], true);
    assert_eq!(
        client.call(json!({"op":"chat-quota-settings"}))["percent"],
        Value::Null
    );
    let reply = client.call(json!({"op":"set-chat-quota-settings", "percent":3}));
    assert_eq!(reply["percent"], 3, "{reply}");
    let quota = client.call(json!({"op":"chat", "chat":chat}))["quota"].clone();
    assert_eq!(quota, json!({"percent":3, "used":0.0, "own":false}));

    // A turn reads where the limit stands as it starts; the reading as it
    // ends finds five more points used, more than the chat's quota.
    let reply = client.call(json!({"op":"send", "chat":chat, "text":"forever"}));
    assert_eq!(reply["ok"], true, "{reply}");
    let deadline = Instant::now() + Duration::from_secs(20);
    while readings().is_none() {
        assert!(Instant::now() < deadline, "the limit was never read");
        thread::sleep(Duration::from_millis(20));
    }
    // Long enough for the host to take in the reading the fake has answered.
    thread::sleep(Duration::from_secs(2));
    assert_eq!(client.call(json!({"op":"cancel", "chat":chat}))["ok"], true);
    let deadline = Instant::now() + Duration::from_secs(20);
    let stopped = loop {
        let reply = client.call(json!({"op":"chat", "chat":chat}));
        if reply["quota_reached"] == true {
            break reply;
        }
        assert!(Instant::now() < deadline, "the chat never stopped: {reply}");
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(stopped["quota"]["percent"], 3, "{stopped}");
    assert!(
        stopped["quota"]["used"].as_f64().unwrap() >= 3.0,
        "{stopped}"
    );
    let tree = client.call(json!({"op":"tree"}));
    let listed = tree["chats"]
        .as_array()
        .unwrap()
        .iter()
        .find(|listed| listed["id"] == chat.as_str())
        .unwrap()
        .clone();
    assert_eq!(listed["quota_reached"], true, "{listed}");
    assert!(listed.get("paused").is_none(), "{listed}");

    // It waits: what the user sends is queued, and neither resuming nor
    // `resume-all` takes it up.
    client.wait_for(json!({"op":"chat", "chat":chat}), |reply| {
        reply["working"] == false
    });
    let reply = client.call(json!({"op":"send", "chat":chat, "text":"later"}));
    assert_eq!(reply["queued"], true, "{reply}");
    let reply = client.call(json!({"op":"send", "chat":chat, "text":"steered", "steer":true}));
    assert_eq!(reply["queued"], true, "{reply}");
    let refused = client.call(json!({"op":"resume-turn", "chat":chat}));
    assert_eq!(refused["ok"], false, "{refused}");
    let refused =
        client.call(json!({"op":"steer-queue", "chat":chat, "index":1, "text":"steered"}));
    assert_eq!(refused["ok"], false, "{refused}");
    let reply = client.call(json!({"op":"resume-all"}));
    assert_eq!(reply["resumed"], json!([]), "{reply}");
    assert_eq!(
        client.call(json!({"op":"chat", "chat":chat}))["queue"],
        json!(["later", "steered"])
    );

    // A new quota of its own lets it go on, and the queue runs.
    let reply = client.call(json!({"op":"set-chat-quota", "chat":chat, "percent":50}));
    assert_eq!(reply["resumed"], true, "{reply}");
    let chat_state = client.wait_for(json!({"op":"chat", "chat":chat}), |reply| {
        reply["working"] == false && reply["queue"] == json!([])
    });
    assert!(chat_state.get("quota_reached").is_none(), "{chat_state}");
    assert_eq!(chat_state["quota"]["percent"], 50, "{chat_state}");
    assert_eq!(chat_state["quota"]["own"], true, "{chat_state}");
}

#[test]
fn a_chat_at_work_is_stopped_once_it_passes_its_quota() {
    let daemon = Daemon::start_with_discovery(true);
    let mut client = daemon.client();
    let folder = client.call(json!({"op":"new-folder", "name":"Project"}));
    assert_eq!(folder["ok"], true, "{folder}");
    let mut new_chat = || {
        let chat = client.call(json!({"op":"new-chat", "folder":folder["id"], "backend":"codex"}));
        assert_eq!(chat["ok"], true, "{chat}");
        chat["id"].as_str().unwrap().to_owned()
    };
    let busy = new_chat();
    let helper = new_chat();
    let readings = || {
        fs::read_to_string(daemon.root.join("codex.usage"))
            .ok()
            .and_then(|used| used.trim().parse::<i64>().ok())
    };
    let reply = client.call(json!({"op":"set-chat-quota-settings", "percent":3}));
    assert_eq!(reply["percent"], 3, "{reply}");
    let reply = client.call(json!({"op":"set-chat-quota", "chat":helper, "percent":null}));
    assert_eq!(reply["ok"], true, "{reply}");

    // A long turn takes the baseline as it starts.
    let reply = client.call(json!({"op":"send", "chat":busy, "text":"forever"}));
    assert_eq!(reply["ok"], true, "{reply}");
    let deadline = Instant::now() + Duration::from_secs(20);
    while readings().is_none() {
        assert!(Instant::now() < deadline, "the limit was never read");
        thread::sleep(Duration::from_millis(20));
    }
    thread::sleep(Duration::from_secs(2));

    // Short turns beside it on the same account are each read as they end,
    // and the long turn takes its share of every rise until it passes its
    // quota and is stopped while still at work.
    let deadline = Instant::now() + Duration::from_secs(25);
    let stopped = loop {
        let state = client.call(json!({"op":"chat", "chat":busy}));
        if state["quota_reached"] == true {
            break state;
        }
        assert!(
            Instant::now() < deadline,
            "the working chat was never stopped: {state}"
        );
        assert_eq!(state["working"], true, "{state}");
        let reply = client.call(json!({"op":"send", "chat":helper, "text":"hello"}));
        assert_eq!(reply["ok"], true, "{reply}");
        client.wait_for(json!({"op":"chat", "chat":helper}), |reply| {
            reply["working"] == false
        });
        thread::sleep(Duration::from_secs(1));
    };
    assert!(
        stopped["quota"]["used"].as_f64().unwrap() >= 3.0,
        "{stopped}"
    );
    let ended = client.wait_for(json!({"op":"chat", "chat":busy}), |reply| {
        reply["working"] == false
    });
    assert_eq!(ended["resumable"], true, "{ended}");
    assert_eq!(ended["quota_reached"], true, "{ended}");
    // The chat without a limit is never held.
    let helper_state = client.call(json!({"op":"chat", "chat":helper}));
    assert!(
        helper_state.get("quota_reached").is_none(),
        "{helper_state}"
    );
    assert!(helper_state.get("quota").is_none(), "{helper_state}");
}

#[test]
fn pausing_a_project_leaves_the_others_running() {
    let daemon = Daemon::start();
    let mut client = daemon.client();
    let mut chat_in = |name: &str| {
        let folder = client.call(json!({"op":"new-folder", "name":name}));
        assert_eq!(folder["ok"], true, "{folder}");
        let chat = client.call(json!({"op":"new-chat", "folder":folder["id"], "backend":"codex"}));
        assert_eq!(chat["ok"], true, "{chat}");
        (
            folder["id"].as_str().unwrap().to_owned(),
            chat["id"].as_str().unwrap().to_owned(),
        )
    };
    let (site, site_chat) = chat_in("Site");
    let (app, app_chat) = chat_in("App");
    let tree = client.call(json!({"op":"tree"}));
    assert_eq!(tree["pause_folders"], true, "{tree}");
    for chat in [&site_chat, &app_chat] {
        let reply = client.call(json!({"op":"send", "chat":chat, "text":"forever"}));
        assert_eq!(reply["ok"], true, "{reply}");
    }

    let reply = client.call(json!({"op":"pause-all", "folder":site}));
    assert_eq!(reply["paused"], json!([site_chat]), "{reply}");
    client.wait_for(json!({"op":"chat", "chat":site_chat}), |reply| {
        reply["working"] == false
    });
    let other = client.call(json!({"op":"chat", "chat":app_chat}));
    assert_eq!(other["working"], true, "{other}");

    // Resuming another project finds nothing paused there.
    let reply = client.call(json!({"op":"resume-all", "folder":app}));
    assert_eq!(reply["resumed"], json!([]), "{reply}");
    let reply = client.call(json!({"op":"resume-all", "folder":site}));
    assert_eq!(reply["resumed"], json!([site_chat]), "{reply}");
    let refused = client.call(json!({"op":"pause-all", "folder":7}));
    assert_eq!(refused["ok"], false, "{refused}");

    // Without a folder it is still every chat.
    client.wait_for(json!({"op":"chat", "chat":site_chat}), |reply| {
        reply["working"] == false
    });
    let reply = client.call(json!({"op":"send", "chat":site_chat, "text":"forever"}));
    assert_eq!(reply["ok"], true, "{reply}");
    let reply = client.call(json!({"op":"pause-all"}));
    assert_eq!(reply["paused"].as_array().unwrap().len(), 2, "{reply}");
}

#[test]
fn a_restart_continues_cut_off_turns_only_when_asked() {
    let continued = |client: &mut Client<UnixStream, UnixStream>, chat: &str| {
        client.call(json!({"op":"messages", "chat":chat}))["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| {
                message["role"] == "user"
                    && message["content"]
                        .as_str()
                        .unwrap()
                        .starts_with("Continue where")
            })
    };
    let mut daemon = Daemon::start();
    let mut client = daemon.client();

    // A crash leaves the turn looking as if it were still running.
    let crashed = daemon.chat(&mut client);
    let handled = daemon.chat(&mut client);
    for chat in [&crashed, &handled] {
        let reply = client.call(json!({"op":"send", "chat":chat, "text":"forever"}));
        assert_eq!(reply["ok"], true, "{reply}");
    }
    let draft = client.call(json!({"op":"set-draft", "chat":crashed, "text":"unsent"}));
    assert_eq!(draft["ok"], true, "{draft}");
    drop(client);
    daemon.child.kill().unwrap();
    daemon.child.wait().unwrap();
    // A second restart before the desktop answers keeps them waiting.
    daemon.restart();
    daemon.child.kill().unwrap();
    daemon.child.wait().unwrap();
    daemon.restart();
    let mut client = daemon.client();
    // Picked up by another client first, so it is not continued a second time.
    assert_eq!(
        client.call(json!({"op":"send", "chat":handled, "text":"hello"}))["ok"],
        true
    );
    let reply = client.call(json!({"op":"resume-interrupted", "resume":true}));
    assert_eq!(reply["resumed"], json!([crashed]), "{reply}");
    assert!(!continued(&mut client, &handled));
    assert_eq!(
        client.call(json!({"op":"chat", "chat":crashed}))["draft"],
        "unsent"
    );
    assert!(continued(&mut client, &crashed));
    let again = client.call(json!({"op":"resume-interrupted", "resume":true}));
    assert_eq!(again["resumed"], json!([]), "{again}");

    // A clean stop ends the turn first, but it still never finished.
    client.wait_for(json!({"op":"chat", "chat":crashed}), |reply| {
        reply["working"] == false
    });
    let stopped = daemon.chat(&mut client);
    assert_eq!(
        client.call(json!({"op":"send", "chat":stopped, "text":"forever"}))["ok"],
        true
    );
    assert_eq!(client.call(json!({"op":"daemon-stop"}))["ok"], true);
    drop(client);
    daemon.child.wait().unwrap();
    daemon.restart();
    let mut client = daemon.client();
    let reply = client.call(json!({"op":"resume-interrupted", "resume":true}));
    assert_eq!(reply["resumed"], json!([stopped]), "{reply}");
    assert!(continued(&mut client, &stopped));

    // With the setting off the interruption is dropped, and asking later does nothing.
    client.wait_for(json!({"op":"chat", "chat":stopped}), |reply| {
        reply["working"] == false
    });
    let declined = daemon.chat(&mut client);
    assert_eq!(
        client.call(json!({"op":"send", "chat":declined, "text":"forever"}))["ok"],
        true
    );
    drop(client);
    daemon.child.kill().unwrap();
    daemon.child.wait().unwrap();
    daemon.restart();
    let mut client = daemon.client();
    let reply = client.call(json!({"op":"resume-interrupted", "resume":false}));
    assert_eq!(reply["resumed"], json!([]), "{reply}");
    let later = client.call(json!({"op":"resume-interrupted", "resume":true}));
    assert_eq!(later["resumed"], json!([]), "{later}");
    assert!(!continued(&mut client, &declined));
}

#[test]
fn a_paired_device_continues_turns_a_restart_cut_off() {
    let mut daemon = Daemon::start();
    let mut local = daemon.client();
    let chat = daemon.chat(&mut local);
    let pairing = local.call(json!({"op":"peer-pairing", "bind":"127.0.0.1", "port":0}));
    assert_eq!(pairing["ok"], true, "{pairing}");
    let (mut remote, session) = daemon.remote(&pairing, None);

    // Before it authenticates, a device has no say.
    let refused = remote.call(json!({"op":"resume-interrupted", "resume":true}));
    assert_eq!(refused["ok"], false, "{refused}");
    let paired = remote.call(json!({"op":"pair", "code":pairing["code"], "name":"Test device"}));
    assert_eq!(paired["ok"], true, "{paired}");
    let sent = remote.call(json!({"op":"send", "chat":chat, "text":"forever"}));
    assert_eq!(sent["ok"], true, "{sent}");
    drop(remote);
    drop(session);
    drop(local);
    daemon.child.kill().unwrap();
    daemon.child.wait().unwrap();
    daemon.restart();

    // The daemon restores its listener before it starts serving the socket.
    assert_eq!(daemon.client().call(json!({"op":"ping"}))["ok"], true);
    let (mut remote, _session) = daemon.remote(&pairing, None);
    let hello = remote.call(json!({"op":"hello", "token":paired["token"]}));
    assert_eq!(hello["ok"], true, "{hello}");
    let reply = remote.call(json!({"op":"resume-interrupted", "resume":true}));
    assert_eq!(reply["resumed"], json!([chat]), "{reply}");
    let messages = remote.call(json!({"op":"messages", "chat":chat}));
    assert!(
        messages["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|message| message["role"] == "user"
                && message["content"]
                    .as_str()
                    .unwrap()
                    .starts_with("Continue where")),
        "{messages}"
    );
    // Answered once, so another device connecting later does nothing.
    let again = remote.call(json!({"op":"resume-interrupted", "resume":true}));
    assert_eq!(again["resumed"], json!([]), "{again}");
}

#[test]
fn update_restart_protects_open_shells() {
    let daemon = Daemon::start();
    let mut client = daemon.client();
    let chat = daemon.chat(&mut client);
    let opened = client
        .call(json!({"op":"terminal-open", "chat":chat, "columns":80, "rows":24, "reuse":false}));
    assert_eq!(opened["ok"], true, "{opened}");
    let reply = client.call(json!({"op":"host-update", "action":"restart"}));
    assert_eq!(reply["ok"], false);
    assert!(
        reply["error"]
            .as_str()
            .unwrap()
            .contains("Close terminal tabs")
    );
    assert_eq!(
        client.call(json!({"op":"terminal-kill", "terminal":opened["id"]}))["ok"],
        true
    );
}

#[cfg(target_os = "linux")]
#[test]
fn installed_cli_reuses_sessions_and_resumes_after_process_loss() {
    let daemon = Daemon::start_with_discovery(true);
    let mut client = daemon.client();
    let chat = daemon.chat(&mut client);
    client.wait_for(json!({"op":"chat", "chat":chat}), |reply| {
        reply["auth_state"] == "signed-in"
    });
    let send = |client: &mut Client<UnixStream, UnixStream>| {
        assert_eq!(
            client.call(json!({"op":"send", "chat":chat, "text":"hello"}))["ok"],
            true
        );
        client.wait_for(json!({"op":"chat", "chat":chat}), |reply| {
            reply["working"] == false
        });
    };
    // Only processes that opened a thread ran turns: the host also starts short
    // ones to ask the assistant for its models.
    let requests = || -> Vec<Value> {
        let frames: Vec<Value> = fs::read_to_string(daemon.root.join("codex.requests"))
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        let turn_processes: Vec<Value> = frames
            .iter()
            .filter(|frame| {
                matches!(
                    frame["frame"]["method"].as_str(),
                    Some("thread/start" | "thread/resume")
                )
            })
            .map(|frame| frame["pid"].clone())
            .collect();
        frames
            .into_iter()
            .filter(|frame| turn_processes.contains(&frame["pid"]))
            .collect()
    };
    send(&mut client);
    send(&mut client);
    let frames = requests();
    assert_eq!(
        frames[0]["home"],
        daemon.root.join("cli-config").to_str().unwrap()
    );
    assert_eq!(
        frames
            .iter()
            .filter(|frame| frame["frame"]["method"] == "initialize")
            .count(),
        1
    );
    assert_eq!(
        frames
            .iter()
            .filter(|frame| frame["frame"]["method"] == "turn/start")
            .count(),
        2
    );
    let pid = frames[0]["pid"].as_i64().unwrap() as i32;
    unsafe {
        libc::kill(pid, libc::SIGKILL);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    while fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| !stat.contains(") Z")) {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    send(&mut client);
    let frames = requests();
    let resumed = frames
        .iter()
        .find(|frame| frame["frame"]["method"] == "thread/resume")
        .unwrap();
    assert_eq!(resumed["frame"]["params"]["threadId"], "thread-test");
    assert_ne!(resumed["pid"], pid);
    assert_eq!(
        client.call(json!({"op":"set-option", "chat":chat, "option":"fast", "value":"true"}))["ok"],
        true
    );
    send(&mut client);
    let frames = requests();
    let launches = frames
        .iter()
        .filter(|frame| frame["frame"]["method"] == "initialize")
        .collect::<Vec<_>>();
    assert_eq!(launches.len(), 3);
    assert!(
        launches.last().unwrap()["argv"]
            .as_array()
            .unwrap()
            .iter()
            .any(|arg| arg == "service_tier=\"priority\"")
    );
}

#[test]
fn a_first_message_names_the_chat_and_later_ones_do_not() {
    let daemon = Daemon::start();
    let mut client = daemon.client();
    let chat = daemon.chat(&mut client);
    let settings = client.call(json!({
        "op":"set-chat-title-settings", "backend":"codex", "model":"gpt-5.5",
    }));
    assert_eq!(settings["models"]["codex"], "gpt-5.5", "{settings}");

    assert_eq!(
        client.call(json!({"op":"send", "chat":chat, "text":"fix the scroll"}))["ok"],
        true
    );
    let named = client.wait_for(json!({"op":"chat", "chat":chat}), |reply| {
        reply["title"] == "Generated title" && reply["working"] == false
    });
    assert_eq!(named["session_title"], "Generated title");

    let titles = fs::read_to_string(daemon.root.join("codex.titles")).unwrap();
    let runs = titles
        .lines()
        .map(|line| serde_json::from_str::<Vec<String>>(line).unwrap())
        .collect::<Vec<_>>();
    assert_eq!(runs.len(), 1, "{titles}");
    assert!(
        runs[0].windows(2).any(|pair| pair == ["-m", "gpt-5.5"]),
        "{titles}"
    );
    assert!(runs[0].contains(&"--ephemeral".to_owned()), "{titles}");
    assert!(
        runs[0]
            .iter()
            .any(|argument| argument.contains("fix the scroll")),
        "{titles}"
    );

    assert_eq!(
        client.call(json!({"op":"send", "chat":chat, "text":"and the header"}))["ok"],
        true
    );
    client.wait_for(json!({"op":"chat", "chat":chat}), |reply| {
        reply["working"] == false
    });
    let titles = fs::read_to_string(daemon.root.join("codex.titles")).unwrap();
    assert_eq!(titles.lines().count(), 1, "{titles}");

    let settings = client.call(json!({"op":"set-chat-title-settings", "enabled":false}));
    assert_eq!(settings["enabled"], false, "{settings}");
    assert_eq!(
        client.call(json!({"op":"chat-title-settings"}))["enabled"],
        false
    );
}

#[test]
fn a_first_turn_waits_for_the_default_the_assistant_reports() {
    let daemon = Daemon::start();
    let mut client = daemon.client();
    // Nothing has been discovered yet, and the send races the probe this starts.
    let chat = daemon.chat(&mut client);
    assert_eq!(
        client.call(json!({"op":"send", "chat":chat, "text":"hello"}))["ok"],
        true
    );
    client.wait_for(json!({"op":"chat", "chat":chat}), |reply| {
        reply["working"] == false
    });
    let requests = fs::read_to_string(daemon.root.join("codex.requests")).unwrap();
    let thread = requests
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|frame| frame["frame"]["method"] == "thread/start")
        .unwrap();
    assert_eq!(thread["frame"]["params"]["model"], "cli-default");
}

#[test]
fn a_first_turn_leaves_a_remembered_model_the_assistant_has_retired() {
    let daemon = Daemon::start();
    let mut client = daemon.client();
    let earlier = daemon.chat(&mut client);
    // Built in, so it is accepted, but the assistant does not offer it.
    assert_eq!(
        client.call(json!({"op":"set-option", "chat":earlier, "option":"model",
            "value":"gpt-5.6-terra"}))["ok"],
        true
    );
    assert_eq!(
        client.call(json!({"op":"set-option", "chat":earlier, "option":"effort",
            "value":"high"}))["ok"],
        true
    );
    // The earlier chat's probe has not answered yet, so the pick is not checked.
    let chat = daemon.chat(&mut client);
    assert_eq!(
        client.call(json!({"op":"send", "chat":chat, "text":"hello"}))["ok"],
        true
    );
    client.wait_for(json!({"op":"chat", "chat":chat}), |reply| {
        reply["working"] == false
    });
    let requests = fs::read_to_string(daemon.root.join("codex.requests")).unwrap();
    let thread = requests
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|frame| frame["frame"]["method"] == "thread/start")
        .unwrap();
    assert_eq!(thread["frame"]["params"]["model"], "cli-default");
}

#[test]
fn a_first_turn_waits_for_the_default_effort_of_a_model_already_chosen() {
    let daemon = Daemon::start();
    let mut client = daemon.client();
    let folder = client.call(json!({"op":"new-folder", "name":"Project"}));
    // A built-in model is accepted and pinned without anything being discovered.
    let settings = client.call(json!({"op":"set-folder-settings", "folder":folder["id"],
        "backend":null, "model":"gpt-5.5", "workdir":null, "repo":null}));
    assert_eq!(settings["ok"], true, "{settings}");
    let chat = client.call(json!({"op":"new-chat", "folder":folder["id"]}));
    assert_eq!(chat["ok"], true, "{chat}");
    let chat = chat["id"].as_str().unwrap();
    assert_eq!(
        client.call(json!({"op":"send", "chat":chat, "text":"hello"}))["ok"],
        true
    );
    client.wait_for(json!({"op":"chat", "chat":chat}), |reply| {
        reply["working"] == false
    });
    let requests = fs::read_to_string(daemon.root.join("codex.requests")).unwrap();
    let turn = requests
        .lines()
        .map(|line| serde_json::from_str::<Value>(line).unwrap())
        .find(|frame| frame["frame"]["method"] == "turn/start")
        .unwrap();
    assert_eq!(turn["frame"]["params"]["effort"], "medium");
}

#[test]
fn agent_turn_and_pending_approval_survive_client_disconnects() {
    let daemon = Daemon::start();
    let mut client = daemon.client();
    let chat = daemon.chat(&mut client);
    assert_eq!(
        client.call(json!({"op":"send", "chat":chat, "text":"wait"}))["ok"],
        true
    );
    client.writer.shutdown(Shutdown::Both).unwrap();
    drop(client);
    let mut client = daemon.client();
    let history = client.wait_for(json!({"op":"messages", "chat":chat}), |reply| {
        reply["messages"].as_array().is_some_and(|messages| {
            messages
                .iter()
                .any(|message| message["content"] == "survived disconnect")
        })
    });
    assert!(
        history["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["content"] == "survived disconnect"),
        "{history}"
    );
    assert_eq!(
        client.call(json!({"op":"send", "chat":chat, "text":"approval"}))["ok"],
        true
    );
    let interaction = client.event("interaction");
    client.writer.shutdown(Shutdown::Both).unwrap();
    drop(client);
    let mut client = daemon.client();
    let snapshot = client.call(json!({"op":"chat", "chat":chat}));
    assert_eq!(
        snapshot["interactions"][0]["request_id"],
        interaction["request_id"]
    );
    assert_eq!(client.call(json!({"op":"respond", "chat":chat,"request_id":interaction["request_id"], "response":{"decision":"accept"}}))["ok"], true);
    assert_eq!(client.call(json!({"op":"respond", "chat":chat,"request_id":interaction["request_id"], "response":{"decision":"accept"}}))["ok"], false);
    let history = client.wait_for(json!({"op":"messages", "chat":chat}), |reply| {
        reply["messages"].as_array().is_some_and(|messages| {
            messages
                .iter()
                .any(|message| message["content"] == "approved")
        })
    });
    assert!(
        history["messages"]
            .as_array()
            .unwrap()
            .iter()
            .any(|m| m["content"] == "approved"),
        "{history}"
    );
}

#[test]
fn bridges_autostart_one_daemon_and_preserve_pairing_after_restart() {
    let mut daemon = Daemon::start();
    let mut local = daemon.client();
    let chat = daemon.chat(&mut local);
    let pairing = local.call(json!({"op":"peer-pairing","bind":"127.0.0.1","port":0}));
    let (mut remote, session) = daemon.remote(&pairing, None);
    let paired =
        remote.call(json!({"op":"pair","code":pairing["code"],"name":"Remembered device"}));
    assert_eq!(paired["ok"], true);
    drop(remote);
    drop(session);
    drop(local);
    daemon.child.kill().unwrap();
    daemon.child.wait().unwrap();
    let root = daemon.root.clone();
    let bridges = (0..2)
        .map(|_| {
            let root = root.clone();
            thread::spawn(move || {
                let mut child = Command::new(env!("CARGO_BIN_EXE_xd-host"))
                    .env("XD_DISABLE_AUTO_UPDATE", "1")
                    .args(["stdio", "--data"])
                    .arg(&root)
                    .env("XD_CODEX_EXECUTABLE", root.join("codex"))
                    .env("HOME", &root)
                    .env("SHELL", "/bin/sh")
                    .stdin(Stdio::piped())
                    .stdout(Stdio::piped())
                    .stderr(Stdio::null())
                    .spawn()
                    .unwrap();
                let mut client = Client {
                    reader: BufReader::new(child.stdout.take().unwrap()),
                    writer: child.stdin.take().unwrap(),
                    next: 1,
                };
                let reply = client.call(json!({"op":"daemon-info"}));
                assert_eq!(reply["ok"], true, "{reply}");
                child.kill().unwrap();
                child.wait().unwrap();
                reply["pid"].as_u64().unwrap()
            })
        })
        .collect::<Vec<_>>();
    let pids = bridges
        .into_iter()
        .map(|b| b.join().unwrap())
        .collect::<Vec<_>>();
    assert_eq!(pids[0], pids[1]);
    let mut local = daemon.client();
    assert_eq!(local.call(json!({"op":"tree"}))["chats"][0]["id"], chat);
    let (mut remote, _session) = daemon.remote(&pairing, None);
    assert_eq!(
        remote.call(json!({"op":"hello","token":paired["token"]}))["ok"],
        true
    );
    assert_eq!(
        remote.call(json!({"op":"send","chat":chat,"text":"forever"}))["ok"],
        true
    );
    let start = Instant::now();
    assert_eq!(remote.call(json!({"op":"cancel","chat":chat}))["ok"], true);
    assert!(start.elapsed() < Duration::from_secs(1));
}

// Leave time for the first bridge to register on a loaded runner: the absence
// timer starts before the daemon accepts its first connection.
const APP_CLOSE_TEST_GRACE: Duration = Duration::from_secs(3);

/// A bridge on `root`'s data, run as the xd app's when `app` is set.
#[track_caller]
fn bridge(
    root: &Path,
    app: bool,
) -> (
    Child,
    Client<std::process::ChildStdout, std::process::ChildStdin>,
) {
    let mut command = Command::new(env!("CARGO_BIN_EXE_xd-host"));
    command
        .env("XD_DISABLE_AUTO_UPDATE", "1")
        .env(
            "XD_APP_CLOSE_GRACE_MS",
            APP_CLOSE_TEST_GRACE.as_millis().to_string(),
        )
        .env_remove("XD_APP_BRIDGE")
        .args(["stdio", "--data"])
        .arg(root)
        .env("XD_CODEX_EXECUTABLE", root.join("codex"))
        .env("HOME", root)
        .env("SHELL", "/bin/sh")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(daemon_log(root));
    if app {
        command.env("XD_APP_BRIDGE", "1");
    }
    let mut child = command.spawn().unwrap();
    let mut client = Client {
        reader: BufReader::new(child.stdout.take().unwrap()),
        writer: child.stdin.take().unwrap(),
        next: 1,
    };
    let reply = client.call(json!({"op":"daemon-info"}));
    assert_eq!(reply["ok"], true, "{reply}");
    (child, client)
}

#[track_caller]
fn assert_stops(daemon: &Daemon) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while daemon.socket.exists() || daemon.answers() {
        assert!(Instant::now() < deadline, "daemon kept running");
        thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn a_daemon_the_app_started_stops_once_no_app_is_left() {
    let past_grace = APP_CLOSE_TEST_GRACE + Duration::from_millis(500);
    let mut daemon = Daemon::start();
    daemon.child.kill().unwrap();
    daemon.child.wait().unwrap();
    let root = daemon.root.clone();

    let (mut first, mut first_client) = bridge(&root, true);
    let info = first_client.call(json!({"op":"daemon-info"}));
    assert_eq!(info["stops_with_app"], true, "{info}");
    let pid = info["pid"].as_u64().unwrap();
    let command = fs::read(format!("/proc/{pid}/cmdline")).unwrap();
    assert!(
        command
            .split(|byte| *byte == 0)
            .any(|part| part == b"--stop-with-app"),
        "{}",
        String::from_utf8_lossy(&command)
    );
    // Another app window and a plain client connect too.
    let (mut second, mut second_client) = bridge(&root, true);
    let mut plain = daemon.client();
    first.kill().unwrap();
    first.wait().unwrap();
    // Past the grace period, the other window still holds it.
    thread::sleep(past_grace);
    assert_eq!(second_client.call(json!({"op":"ping"}))["ok"], true);
    assert_eq!(plain.call(json!({"op":"ping"}))["ok"], true);
    // Closing the last one stops it, even with a plain client still connected.
    drop(second_client);
    second.kill().unwrap();
    second.wait().unwrap();
    assert_stops(&daemon);
    drop(plain);

    // A daemon a plain bridge started keeps running when the app leaves.
    let (mut plain_bridge, _plain_client) = bridge(&root, false);
    let (mut app, _app_client) = bridge(&root, true);
    app.kill().unwrap();
    app.wait().unwrap();
    plain_bridge.kill().unwrap();
    plain_bridge.wait().unwrap();
    thread::sleep(past_grace);
    assert!(daemon.answers(), "a daemon started without the app stopped");
}

/// Stands in for the previous build's daemon, which a test binary cannot be.
struct StaleDaemon {
    root: PathBuf,
    socket: PathBuf,
    requests: Arc<Mutex<Vec<Value>>>,
    info: Arc<Mutex<Value>>,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}
impl StaleDaemon {
    fn start(allow_restart: bool) -> Self {
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("xd-stale-{}", uuid::Uuid::new_v4()));
        let data = root.join("data");
        fs::create_dir_all(data.join("Workspaces")).unwrap();
        let data = fs::canonicalize(data).unwrap();
        let digest = format!(
            "{:x}",
            Sha256::digest(data.join("chats.db").as_os_str().as_encoded_bytes())
        );
        let runtime = PathBuf::from(format!("/tmp/xd-{}", unsafe { libc::geteuid() }));
        fs::create_dir_all(&runtime).unwrap();
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
        let socket = runtime.join(format!("daemon-{}.sock", &digest[..24]));
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let info = Arc::new(Mutex::new(json!({
            "ok": true,
            "version": "0.0.0-stale",
            "protocol": 2,
            "build": "stale",
            "pid": 1,
            "workspaces": data.join("Workspaces"),
        })));
        let thread = {
            let (requests, stop, socket) = (requests.clone(), stop.clone(), socket.clone());
            let info = info.clone();
            thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    let Ok((stream, _)) = listener.accept() else {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    };
                    stream.set_nonblocking(false).unwrap();
                    let mut writer = stream.try_clone().unwrap();
                    for line in BufReader::new(stream).lines() {
                        let request: Value = serde_json::from_str(&line.unwrap()).unwrap();
                        requests.lock().unwrap().push(request.clone());
                        let restart = request["action"] == "restart";
                        let mut reply = match request["op"].as_str() {
                            Some("daemon-info") => info.lock().unwrap().clone(),
                            Some("host-update") if restart && !allow_restart => {
                                json!({"ok": false, "error": "Close terminal tabs"})
                            }
                            Some("host-update") => {
                                json!({"ok": true, "supported": true, "state": "idle"})
                            }
                            _ => json!({"ok": false}),
                        };
                        reply["_xd_request"] = request["_xd_request"].clone();
                        writeln!(writer, "{reply}").unwrap();
                        if restart && allow_restart {
                            stop.store(true, Ordering::Release);
                            let _ = fs::remove_file(&socket);
                            return;
                        }
                    }
                }
            })
        };
        Self {
            root,
            socket,
            requests,
            info,
            stop,
            thread: Some(thread),
        }
    }
    fn report(&self, field: &str, value: Value) {
        self.info.lock().unwrap()[field] = value;
    }
    /// A host binary laid out the way the installer lays it out.
    fn install_host(&self) -> PathBuf {
        let libexec = self.root.join(".local/opt/xd/libexec");
        fs::create_dir_all(&libexec).unwrap();
        let installer = libexec.join("install.sh");
        fs::write(&installer, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&installer, fs::Permissions::from_mode(0o755)).unwrap();
        let host = libexec.join("xd-host");
        // A link cannot hit ETXTBSY from a copy still open during another fork.
        fs::hard_link(env!("CARGO_BIN_EXE_xd-host"), &host).unwrap();
        fs::canonicalize(host).unwrap()
    }
    fn bridge(&self, host: &Path) -> Child {
        self.bridge_as(host, false)
    }
    /// A bridge, run as the xd app's when `app` is set.
    fn bridge_as(&self, host: &Path, app: bool) -> Child {
        let mut command = Command::new(host);
        if app {
            command.env("XD_APP_BRIDGE", "1");
        } else {
            command.env_remove("XD_APP_BRIDGE");
        }
        command
            .args(["stdio", "--data"])
            .arg(self.root.join("data"))
            .env("HOME", &self.root)
            .env("SHELL", "/bin/sh")
            .env("XD_DISABLE_AUTO_UPDATE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }
    fn rejection(&self, host: &Path) -> String {
        let output = self.bridge(host).wait_with_output().unwrap();
        assert!(!output.status.success());
        String::from_utf8(output.stderr).unwrap()
    }
    fn restart_requests(&self) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request["action"] == "restart")
            .count()
    }
}
impl Drop for StaleDaemon {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.thread.take().unwrap().join();
        let _ = fs::remove_file(&self.socket);
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn assert_bridge_replaces(stale: &StaleDaemon, host: &Path) -> Value {
    assert_bridge_replaces_as(stale, host, false)
}
fn assert_bridge_replaces_as(stale: &StaleDaemon, host: &Path, app: bool) -> Value {
    let mut bridge = stale.bridge_as(host, app);
    let mut stdin = bridge.stdin.take().unwrap();
    let mut stdout = BufReader::new(bridge.stdout.take().unwrap());
    writeln!(stdin, "{}", json!({"op":"daemon-info","_xd_request":1})).unwrap();
    let info = loop {
        let mut line = String::new();
        if stdout.read_line(&mut line).unwrap() == 0 {
            let mut error = String::new();
            let mut stderr = bridge.stderr.take().unwrap();
            stderr.read_to_string(&mut error).unwrap();
            panic!("bridge closed: {error}");
        }
        let frame: Value = serde_json::from_str(&line).unwrap();
        if frame["_xd_request"] == 1 {
            break frame;
        }
    };
    assert_eq!(stale.restart_requests(), 1);
    assert_eq!(info["version"], env!("CARGO_PKG_VERSION"), "{info}");
    assert_eq!(info["executable"], host.to_str().unwrap());
    // Only cleanup: this test isn't about the stop acknowledgement.
    writeln!(stdin, "{}", json!({"op":"daemon-stop"})).unwrap();
    bridge.wait().unwrap();
    info
}

#[test]
fn bridge_replaces_an_idle_daemon_left_behind_by_an_update() {
    let stale = StaleDaemon::start(true);
    let host = stale.install_host();
    stale.report("executable", json!(host));
    assert_bridge_replaces(&stale, &host);
}

#[test]
fn a_daemon_started_during_replacement_keeps_the_old_one_s_lifetime() {
    // One started by hand, replaced by the app's bridge, keeps running.
    let stale = StaleDaemon::start(true);
    let host = stale.install_host();
    stale.report("executable", json!(host));
    let info = assert_bridge_replaces_as(&stale, &host, true);
    assert_eq!(info["stops_with_app"], false, "{info}");
    drop(stale);

    // One the app started, replaced by a plain bridge, still stops with it.
    let stale = StaleDaemon::start(true);
    let host = stale.install_host();
    stale.report("executable", json!(host));
    stale.report("stops_with_app", json!(true));
    let info = assert_bridge_replaces_as(&stale, &host, false);
    assert_eq!(info["stops_with_app"], true, "{info}");
}

#[test]
fn bridge_replaces_an_idle_daemon_from_before_executable_was_reported() {
    let stale = StaleDaemon::start(true);
    let host = stale.install_host();
    // A real process started from the installed path, identified only by its
    // command line. Its own database keeps it apart from the bridge's daemon.
    let other = stale.root.join("other");
    fs::create_dir_all(other.join("Workspaces")).unwrap();
    let mut legacy = Command::new(&host)
        .arg("daemon")
        .arg("--database")
        .arg(other.join("chats.db"))
        .arg("--workspaces")
        .arg(other.join("Workspaces"))
        .env("HOME", &stale.root)
        .env("XD_DISABLE_AUTO_UPDATE", "1")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    stale.report("pid", json!(legacy.id()));
    assert_bridge_replaces(&stale, &host);
    legacy.kill().unwrap();
    legacy.wait().unwrap();
}

#[test]
fn bridge_keeps_a_busy_daemon_running_and_explains_how_to_stop_it() {
    let stale = StaleDaemon::start(false);
    let host = stale.install_host();
    stale.report("executable", json!(host));
    let error = stale.rejection(&host);
    assert_eq!(stale.restart_requests(), 1);
    assert!(
        error.contains("chats, their background agents and shells, or terminals are active"),
        "{error}"
    );
    assert!(error.contains("daemon-stop --data"), "{error}");
}

#[test]
fn an_app_bridge_holds_a_busy_daemon_while_it_waits_to_restart_it() {
    let stale = StaleDaemon::start(false);
    let host = stale.install_host();
    stale.report("executable", json!(host));
    let output = Command::new(&host)
        .args(["stdio", "--data"])
        .arg(stale.root.join("data"))
        .env("HOME", &stale.root)
        .env("SHELL", "/bin/sh")
        .env("XD_DISABLE_AUTO_UPDATE", "1")
        .env("XD_APP_BRIDGE", "1")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(!output.status.success());
    let requests = stale.requests.lock().unwrap().clone();
    let app = requests
        .iter()
        .position(|request| request["op"] == "app-client");
    let restart = requests
        .iter()
        .position(|request| request["action"] == "restart");
    // Registered first, so the app's retries keep the busy daemon running.
    assert!(
        matches!((app, restart), (Some(app), Some(restart)) if app < restart),
        "{requests:?}"
    );
}

/// What the daemon the Windows app left in WSL answers when asked to restart.
#[derive(Clone, Copy, PartialEq)]
enum AppDaemon {
    /// A version from before it could: it refuses, having checked it is idle.
    CannotRestart,
    /// Any version with chats, agents or terminals at work.
    Busy,
    /// This version, idle: it restarts into the copy the app replaced.
    Restarts,
}

/// The daemon the Windows app's previous version left running inside WSL: it
/// belongs to no installation, so it supports no update of its own.
struct StaleAppDaemon {
    root: PathBuf,
    socket: PathBuf,
    requests: Arc<Mutex<Vec<Value>>>,
    legacy: Child,
    stop: Arc<AtomicBool>,
    thread: Option<thread::JoinHandle<()>>,
}
impl StaleAppDaemon {
    fn start(daemon: AppDaemon) -> Self {
        Self::start_as(daemon, true)
    }
    /// `stops_with_app` is whether the app started the daemon.
    fn start_as(daemon: AppDaemon, stops_with_app: bool) -> Self {
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
            .join(format!("xd-stale-app-{}", uuid::Uuid::new_v4()));
        let data = root.join("data");
        fs::create_dir_all(data.join("Workspaces")).unwrap();
        fs::create_dir_all(data.join("runtime/v1")).unwrap();
        let data = fs::canonicalize(data).unwrap();
        // Where the Windows app copies its host before running it.
        let host = data.join("runtime/v1/xd-host");
        fs::hard_link(env!("CARGO_BIN_EXE_xd-host"), &host).unwrap();
        // A real process started from that path stands in for the old
        // daemon's command line. Its own database keeps it out of the way.
        let other = root.join("other");
        fs::create_dir_all(other.join("Workspaces")).unwrap();
        let legacy = Command::new(&host)
            .arg("daemon")
            .arg("--database")
            .arg(other.join("chats.db"))
            .arg("--workspaces")
            .arg(other.join("Workspaces"))
            .env("HOME", &root)
            .env("XD_DISABLE_AUTO_UPDATE", "1")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let digest = format!(
            "{:x}",
            Sha256::digest(data.join("chats.db").as_os_str().as_encoded_bytes())
        );
        let runtime = PathBuf::from(format!("/tmp/xd-{}", unsafe { libc::geteuid() }));
        fs::create_dir_all(&runtime).unwrap();
        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o700)).unwrap();
        let socket = runtime.join(format!("daemon-{}.sock", &digest[..24]));
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        let requests = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let info = json!({
            "ok": true,
            "version": "0.0.0-stale",
            "protocol": 2,
            "build": "stale",
            "pid": legacy.id(),
            "workspaces": data.join("Workspaces"),
            // Earlier versions name no executable outside an installation.
            "executable": (daemon == AppDaemon::Restarts).then(|| host.clone()),
            "stops_with_app": stops_with_app,
        });
        let thread = {
            let (requests, stop, socket) = (requests.clone(), stop.clone(), socket.clone());
            thread::spawn(move || {
                while !stop.load(Ordering::Acquire) {
                    let Ok((stream, _)) = listener.accept() else {
                        thread::sleep(Duration::from_millis(5));
                        continue;
                    };
                    stream.set_nonblocking(false).unwrap();
                    let mut writer = stream.try_clone().unwrap();
                    for line in BufReader::new(stream).lines() {
                        let request: Value = serde_json::from_str(&line.unwrap()).unwrap();
                        requests.lock().unwrap().push(request.clone());
                        let restart = request["action"] == "restart";
                        let restarting = restart && daemon == AppDaemon::Restarts;
                        let stopping = request["op"] == "daemon-stop";
                        let mut reply = match request["op"].as_str() {
                            Some("daemon-info") => info.clone(),
                            Some("app-client") | Some("daemon-stop") => json!({"ok": true}),
                            Some("host-update") if restart && daemon == AppDaemon::Busy => json!({
                                "ok": false,
                                "error": "Close terminal tabs and wait for active chats and their background agents and shells to finish before restarting for an update.",
                            }),
                            // The text released daemons answer with, spelled
                            // out: the bridge has to recognise exactly this.
                            Some("host-update") if restart && !restarting => json!({
                                "ok": false,
                                "error": "This host's installation cannot restart itself.",
                            }),
                            Some("host-update") => {
                                json!({"ok": true, "supported": false, "state": "idle"})
                            }
                            _ => json!({"ok": false}),
                        };
                        reply["_xd_request"] = request["_xd_request"].clone();
                        writeln!(writer, "{reply}").unwrap();
                        if stopping || restarting {
                            stop.store(true, Ordering::Release);
                            let _ = fs::remove_file(&socket);
                            return;
                        }
                    }
                }
            })
        };
        Self {
            root,
            socket,
            requests,
            legacy,
            stop,
            thread: Some(thread),
        }
    }
    fn host(&self) -> PathBuf {
        fs::canonicalize(self.root.join("data/runtime/v1/xd-host")).unwrap()
    }
    /// The bridge the Windows app runs from the copy it has just replaced.
    fn bridge(&self) -> Child {
        Command::new(self.host())
            .args(["stdio", "--data"])
            .arg(self.root.join("data"))
            .env("HOME", &self.root)
            .env("SHELL", "/bin/sh")
            .env("XD_DISABLE_AUTO_UPDATE", "1")
            .env("XD_APP_BRIDGE", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }
    fn asked(&self, operation: &str) -> usize {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request["op"] == operation)
            .count()
    }
}
impl Drop for StaleAppDaemon {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let _ = self.thread.take().unwrap().join();
        let _ = self.legacy.kill();
        let _ = self.legacy.wait();
        let _ = fs::remove_file(&self.socket);
        let _ = fs::remove_dir_all(&self.root);
    }
}

/// Runs the app's bridge against the stale daemon until this build's daemon
/// answers through it, and returns that daemon's description.
fn app_bridge_reaches_this_build(stale: &StaleAppDaemon) -> Value {
    let mut bridge = stale.bridge();
    let mut stdin = bridge.stdin.take().unwrap();
    let mut stdout = BufReader::new(bridge.stdout.take().unwrap());
    writeln!(stdin, "{}", json!({"op":"daemon-info","_xd_request":1})).unwrap();
    let info = loop {
        let mut line = String::new();
        if stdout.read_line(&mut line).unwrap() == 0 {
            let mut error = String::new();
            bridge
                .stderr
                .take()
                .unwrap()
                .read_to_string(&mut error)
                .unwrap();
            panic!("bridge closed: {error}");
        }
        let frame: Value = serde_json::from_str(&line).unwrap();
        if frame["_xd_request"] == 1 {
            break frame;
        }
    };
    // This build's daemon answers now, and still stops with the app.
    assert_eq!(info["version"], env!("CARGO_PKG_VERSION"), "{info}");
    assert_eq!(info["stops_with_app"], true, "{info}");
    // It runs from the copy the app replaced, and can restart from it later.
    assert_eq!(info["executable"], json!(stale.host()), "{info}");
    writeln!(stdin, "{}", json!({"op":"daemon-stop"})).unwrap();
    bridge.wait().unwrap();
    info
}

#[test]
fn the_windows_apps_bridge_replaces_the_idle_daemon_its_last_version_left_in_wsl() {
    let stale = StaleAppDaemon::start(AppDaemon::CannotRestart);
    app_bridge_reaches_this_build(&stale);
    // The old daemon was asked to stop, once, after saying it was idle.
    assert_eq!(stale.asked("daemon-stop"), 1);
}

#[test]
fn a_daemon_of_this_version_left_in_wsl_restarts_itself_and_is_never_stopped() {
    let stale = StaleAppDaemon::start(AppDaemon::Restarts);
    app_bridge_reaches_this_build(&stale);
    assert_eq!(stale.asked("daemon-stop"), 0);
}

#[test]
fn a_daemon_the_windows_app_started_restarts_from_the_apps_copy() {
    // The real daemon this time: the stand-in only gets out of the way.
    let stale = StaleAppDaemon::start(AppDaemon::Restarts);
    let ask = |bridge: &mut Child, request: Value| -> Value {
        let stdin = bridge.stdin.as_mut().unwrap();
        writeln!(stdin, "{request}").unwrap();
        let mut stdout = BufReader::new(bridge.stdout.as_mut().unwrap());
        loop {
            let mut line = String::new();
            assert_ne!(stdout.read_line(&mut line).unwrap(), 0, "bridge closed");
            let frame: Value = serde_json::from_str(&line).unwrap();
            if frame["_xd_request"] == request["_xd_request"] {
                break frame;
            }
        }
    };
    let mut bridge = stale.bridge();
    let before = ask(&mut bridge, json!({"op":"daemon-info","_xd_request":1}));
    assert_eq!(before["version"], env!("CARGO_PKG_VERSION"), "{before}");
    let restart = ask(
        &mut bridge,
        json!({"op":"host-update","action":"restart","_xd_request":2}),
    );
    assert_eq!(restart["ok"], true, "{restart}");
    // The daemon re-executes, which ends this connection and the bridge.
    bridge.wait().unwrap();

    let mut bridge = stale.bridge();
    let after = ask(&mut bridge, json!({"op":"daemon-info","_xd_request":1}));
    // Re-executed in place: the same process, started as it was before.
    assert_eq!(after["pid"], before["pid"], "{after}");
    assert_eq!(after["executable"], json!(stale.host()), "{after}");
    assert_eq!(after["stops_with_app"], true, "{after}");
    ask(&mut bridge, json!({"op":"daemon-stop","_xd_request":2}));
    bridge.wait().unwrap();
}

#[test]
fn the_windows_apps_bridge_leaves_a_busy_daemon_in_wsl_to_finish_its_work() {
    let stale = StaleAppDaemon::start(AppDaemon::Busy);
    let output = stale.bridge().wait_with_output().unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(
        error.contains("chats, their background agents and shells, or terminals are active"),
        "{error}"
    );
    assert_eq!(
        stale.asked("daemon-stop"),
        0,
        "a busy daemon is never stopped"
    );
}

#[test]
fn the_windows_apps_bridge_never_stops_a_daemon_someone_started_by_hand() {
    // Idle, and running from the app's own copy, but not the app's to stop.
    let stale = StaleAppDaemon::start_as(AppDaemon::CannotRestart, false);
    let output = stale.bridge().wait_with_output().unwrap();
    assert!(!output.status.success());
    let error = String::from_utf8(output.stderr).unwrap();
    assert!(error.contains("different xd daemon version"), "{error}");
    assert_eq!(stale.asked("daemon-stop"), 0);
    assert_eq!(
        stale
            .requests
            .lock()
            .unwrap()
            .iter()
            .filter(|request| request["action"] == "restart")
            .count(),
        0,
        "nor is it asked to restart"
    );
}

fn assert_bridge_leaves_running(stale: &StaleDaemon, host: &Path) {
    let error = stale.rejection(host);
    assert_eq!(stale.restart_requests(), 0);
    assert!(error.contains("different xd daemon version"), "{error}");
}

#[test]
fn bridge_never_restarts_a_daemon_it_cannot_replace() {
    // A development build sharing the data directory of an installed daemon.
    let stale = StaleDaemon::start(true);
    let host = stale.install_host();
    stale.report("executable", json!(host));
    assert_bridge_leaves_running(&stale, Path::new(env!("CARGO_BIN_EXE_xd-host")));
    drop(stale);

    // An installed bridge whose daemon came from another install.
    let stale = StaleDaemon::start(true);
    let host = stale.install_host();
    stale.report("executable", json!("/elsewhere/libexec/xd-host"));
    assert_bridge_leaves_running(&stale, &host);
    drop(stale);

    // An older daemon whose command line doesn't name this install (PID 1).
    let stale = StaleDaemon::start(true);
    let host = stale.install_host();
    assert_bridge_leaves_running(&stale, &host);
}

#[test]
fn bridge_never_restarts_a_daemon_serving_other_workspaces() {
    let stale = StaleDaemon::start(true);
    let host = stale.install_host();
    stale.report("executable", json!(host));
    stale.report("workspaces", json!("/elsewhere/Workspaces"));
    let error = stale.rejection(&host);
    assert_eq!(stale.restart_requests(), 0);
    assert!(error.contains("different workspace directory"), "{error}");
}

#[test]
fn snapshots_preserve_text_tool_order_without_replaying_a_committed_segment() {
    let daemon = Daemon::start();
    let mut client = daemon.client();
    let chat = daemon.chat(&mut client);
    assert_eq!(
        client.call(json!({"op":"send","chat":chat,"text":"mixed"}))["ok"],
        true
    );
    let snapshot = client.wait_for(json!({"op":"chat","chat":chat}), |reply| {
        reply["segment"] == "after tool"
            && reply["interactions"]
                .as_array()
                .is_some_and(|items| !items.is_empty())
    });
    assert_eq!(snapshot["segment"], "after tool");
    let active_history = client.call(json!({"op":"messages","chat":chat}));
    assert_eq!(
        active_history["messages"].as_array().unwrap().len(),
        1,
        "live rows must come from the snapshot until the turn ends"
    );
    assert!(
        snapshot["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["tool"] == false && item["text"] == "before tool")
    );
    assert_eq!(
        client.call(json!({"op":"respond", "chat":chat,
            "request_id":snapshot["interactions"][0]["request_id"],
            "response":{"decision":"accept"}}))["ok"],
        true
    );
    let history = client.wait_for(json!({"op":"messages","chat":chat}), |reply| {
        reply["messages"].as_array().is_some_and(|messages| {
            messages
                .iter()
                .any(|message| message["content"] == "after tool")
        })
    });
    let messages = history["messages"].as_array().unwrap();
    let before = messages
        .iter()
        .position(|message| message["content"] == "before tool")
        .unwrap();
    let tool = messages
        .iter()
        .position(|message| message["role"] == "tool")
        .unwrap();
    let after = messages
        .iter()
        .position(|message| message["content"] == "after tool")
        .unwrap();
    assert!(before < tool && tool < after);
}

#[test]
fn shell_panes_are_shared_and_outlive_their_client() {
    let daemon = Daemon::start();
    let mut first = daemon.client();
    let opened = first.call(json!({"op":"terminal-open","chat":"global:daemon-test","columns":80,"rows":24,"reuse":true}));
    assert_eq!(opened["ok"], true, "{opened}");
    let id = opened["id"].as_str().unwrap().to_owned();
    use base64::{Engine as _, engine::general_purpose::STANDARD};
    assert_eq!(first.call(json!({"op":"terminal-input","terminal":id,"data":STANDARD.encode(b"printf 'owned-by-daemon\n'\n")}))["ok"],true);
    first.writer.shutdown(Shutdown::Both).unwrap();
    drop(first);
    thread::sleep(Duration::from_millis(100));
    let mut second = daemon.client();
    let sessions = second.call(json!({"op":"terminal-list","chat":"global:daemon-test"}));
    assert_eq!(sessions["terminals"][0]["id"], id, "{sessions}");
    let reused = second.call(json!({"op":"terminal-open","chat":"global:daemon-test","columns":80,"rows":24,"reuse":true}));
    assert_eq!(reused["id"], id);
}

#[test]
fn a_new_worktree_being_made_does_not_hold_up_the_clients_other_requests() {
    let daemon = Daemon::start();
    let repo = daemon.root.join("repo");
    fs::create_dir(&repo).unwrap();
    let git = |args: &[&str]| {
        let status = Command::new("git")
            .args(["-c", "user.name=xd", "-c", "user.email=xd@example.com"])
            .args(args)
            .current_dir(&repo)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "git {args:?}");
    };
    git(&["init", "-q", "-b", "main"]);
    fs::write(repo.join("README.md"), "hello\n").unwrap();
    git(&["add", "README.md"]);
    git(&["commit", "-q", "-m", "first"]);
    // Checking out the new worktree waits until the test lets it go.
    let release = daemon.root.join("release-checkout");
    let hook = repo.join(".git/hooks/post-checkout");
    fs::write(
        &hook,
        format!(
            "#!/bin/sh\nwhile [ ! -e '{}' ]; do sleep 0.05; done\n",
            release.display()
        ),
    )
    .unwrap();
    fs::set_permissions(&hook, fs::Permissions::from_mode(0o755)).unwrap();

    // Generous timeouts: on a loaded machine making six worktrees, even
    // once let go, can take a while. The hooks hold every checkout until
    // released, so a tree answered meanwhile was not waiting behind them.
    let patient = Duration::from_secs(120);
    let mut client = daemon.client();
    client
        .reader
        .get_ref()
        .set_read_timeout(Some(patient))
        .unwrap();
    let folder = client.call(json!({"op":"new-folder", "name":"Repo", "repo":repo}));
    assert_eq!(folder["ok"], true, "{folder}");
    // More than are set up at once: the rest wait in their own line.
    let creating = (9_000..9_006).collect::<Vec<u64>>();
    for id in &creating {
        writeln!(
            client.writer,
            "{}",
            json!({"op":"new-chat", "folder":folder["id"], "backend":"codex",
                "worktree":{"kind":"new"}, "_xd_request":id})
        )
        .unwrap();
    }
    client.writer.flush().unwrap();

    // The tree comes back while the worktrees are still being checked out,
    // rather than this read timing out.
    client
        .reader
        .get_ref()
        .set_read_timeout(Some(Duration::from_secs(60)))
        .unwrap();
    let tree = client.call(json!({"op":"tree"}));
    assert_eq!(tree["ok"], true, "{tree}");
    assert!(!release.exists());

    fs::write(&release, "").unwrap();
    client
        .reader
        .get_ref()
        .set_read_timeout(Some(patient))
        .unwrap();
    let mut made = Vec::new();
    while made.len() < creating.len() {
        let frame = client.frame();
        if frame.get("_xd_request").is_some() {
            assert_eq!(frame["ok"], true, "{frame}");
            made.push(frame["id"].as_str().unwrap().to_owned());
        }
    }
    let tree = client.call(json!({"op":"tree"}));
    let listed = tree["chats"].as_array().unwrap();
    for id in &made {
        assert!(listed.iter().any(|chat| chat["id"] == *id), "{tree}");
    }

    // A client that half-closes after asking still gets its answer.
    let mut leaving = daemon.client();
    writeln!(
        leaving.writer,
        "{}",
        json!({"op":"new-chat", "folder":folder["id"], "backend":"codex",
            "worktree":{"kind":"new"}, "_xd_request":7})
    )
    .unwrap();
    leaving.writer.flush().unwrap();
    leaving.writer.shutdown(Shutdown::Write).unwrap();
    leaving
        .reader
        .get_ref()
        .set_read_timeout(Some(patient))
        .unwrap();
    let answer = loop {
        let frame = leaving.frame();
        if frame["_xd_request"] == 7 {
            break frame;
        }
    };
    assert_eq!(answer["ok"], true, "{answer}");
}

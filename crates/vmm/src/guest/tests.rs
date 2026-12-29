use super::*;
use crate::agent::Agent;
use serde_json::Value;
use std::sync::mpsc;

/// What a file of the pretended guest contains, or its error.
type Files = HashMap<String, Result<Vec<u8>, &'static str>>;

/// Where PowerShell leaves the list of files.
const WINDOWS_LIST: &str = r"C:\Windows\Temp\list";

/// A guest whose agent answers as that of QEMU.
#[derive(Default)]
struct Guest {
    /// What `find` or PowerShell prints.
    list: Vec<u8>,
    errors: &'static str,
    /// The exit code of these.
    exit: u32,
    files: Files,
    open: HashMap<u64, (Vec<u8>, usize)>,
    handles: u64,
    /// Everything that it had to do.
    log: Vec<String>,
    /// Commands that run until they are stopped.
    endless: bool,
    stops: usize,
    /// Reads until it restarts.
    reads_left: Option<usize>,
    /// Sends other data than it should.
    hostile: bool,
    /// Loses the output of commands.
    loses: bool,
}

impl Guest {
    fn answer(&mut self, request: &Value) -> Option<Value> {
        let arguments = &request["arguments"];
        let handle = arguments["handle"].as_u64().unwrap_or_default();
        let text = |value: &Value| value.as_str().unwrap_or_default().to_owned();
        let name = text(&request["execute"]);
        Some(match &name[..] {
            "guest-sync-delimited" => arguments["id"].clone(),
            "guest-exec" => {
                let args = arguments["arg"].as_array().unwrap();
                let args = args.iter().map(text).collect::<Vec<_>>().join(" ");
                let command = format!("{} {args}", text(&arguments["path"]));
                self.stops += usize::from(command.contains("kill"));
                if command.starts_with("powershell.exe") {
                    let list = std::mem::replace(&mut self.list, WINDOWS_LIST.into());
                    self.files.insert(WINDOWS_LIST.into(), Ok(list));
                }
                self.log.push(command);
                json!({"pid": 7})
            }
            "guest-exec-status" if self.endless && self.stops < 2 => json!({"exited": false}),
            "guest-exec-status" if self.endless => json!({"exited": true, "signal": 9}),
            "guest-exec-status" => json!({
                "exited": true,
                "exitcode": self.exit,
                "out-data": BASE64_STANDARD.encode(&self.list),
                "err-data": BASE64_STANDARD.encode(self.errors),
            }),
            "guest-file-open" => match self.files.get(&text(&arguments["path"])) {
                Some(Ok(data)) => {
                    self.handles += 1;
                    self.open.insert(self.handles, (data.clone(), 0));
                    json!(self.handles)
                }
                Some(Err(error)) => return Some(json!({"error": {"desc": error}})),
                None => return Some(json!({"error": {"desc": "No such file"}})),
            },
            "guest-file-read" => {
                if let Some(left) = &mut self.reads_left {
                    *left = left.checked_sub(1)?;
                }
                let count = arguments["count"].as_u64().unwrap() as usize;
                let (data, at) = self.open.get_mut(&handle).unwrap();
                let part = &data[*at..data.len().min(*at + count)];
                *at += part.len();
                let mut reply = json!({"count": part.len(), "eof": part.len() < count});
                if self.hostile {
                    reply["buf-b64"] = json!(BASE64_STANDARD.encode(vec![0; count + 1]));
                } else if !part.is_empty() {
                    reply["buf-b64"] = json!(BASE64_STANDARD.encode(part));
                }
                reply
            }
            "guest-file-close" => {
                self.open.remove(&handle).unwrap();
                json!({})
            }
            _ => panic!("{request}"),
        })
    }

    /// Answer the calls of a session until the returned guard goes away.
    fn run(self, session: &GuestSession) -> Running {
        let (mut agent, (wake, woken)) = (Agent::default(), mpsc::channel());
        let stop = wake.clone();
        agent.connect(
            session.agent(),
            Arc::new(move || {
                let _ = wake.send(false);
            }),
        );
        let mut guest = self;
        let thread = std::thread::spawn(move || {
            while !matches!(
                woken.recv_timeout(Duration::from_millis(100)),
                Ok(true) | Err(mpsc::RecvTimeoutError::Disconnected)
            ) {
                let mut next = agent.poll();
                while let Some(bytes) = next {
                    let start = usize::from(bytes[0] == 0xff);
                    let request: Value = serde_json::from_slice(&bytes[start..]).unwrap();
                    if guest.loses && request["execute"] == "guest-exec-status" {
                        break;
                    }
                    let Some(reply) = guest.answer(&request) else {
                        agent.reset();
                        break;
                    };
                    let reply = match reply.get("error") {
                        Some(_) => reply,
                        None => json!({ "return": reply }),
                    };
                    next = agent.receive(format!("{reply}\n").as_bytes());
                }
            }
            guest
        });
        Running(stop, Some(thread))
    }
}

struct Running(mpsc::Sender<bool>, Option<std::thread::JoinHandle<Guest>>);

impl Running {
    fn stop(mut self) -> Guest {
        let _ = self.0.send(true);
        self.1.take().unwrap().join().unwrap()
    }
}

fn wait(session: &GuestSession) -> CopyStatus {
    session.wait_while(Duration::from_secs(20), |state| state.copying);
    let status = session.copy_status();
    assert!(status.finished, "{status:?}");
    session.finish();
    status
}

fn list(entries: &[(&str, usize, &str)]) -> Vec<u8> {
    let entry = |(kind, size, path): &(&str, usize, &str)| {
        format!("{kind}\0{size}\0{}.5000000000\0{path}\0", 1_600_000_000)
    };
    entries.iter().map(entry).collect::<String>().into()
}

fn request(path: &str, folder: &Path) -> CopyOut {
    CopyOut {
        paths: vec![path.into()],
        folder: folder.into(),
    }
}

/// All paths below a folder with the size of files, in order.
fn tree(folder: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for entry in fs::read_dir(folder).unwrap() {
        let entry = entry.unwrap();
        let name = entry.file_name().into_string().unwrap();
        if entry.file_type().unwrap().is_dir() {
            found.push(format!("{name}/"));
            found.extend(tree(&entry.path()).iter().map(|t| format!("{name}/{t}")));
        } else {
            found.push(format!("{name} {}", entry.metadata().unwrap().len()));
        }
    }
    found.sort();
    found
}

#[test]
fn copies_a_folder() {
    let folder = tempfile::tempdir().unwrap();
    fs::create_dir(folder.path().join("data")).unwrap();
    let large: Vec<u8> = (0..5 * PART as usize / 2)
        .map(|i| (i % 251) as u8)
        .collect();
    let files = [
        ("a.txt", b"hello".to_vec()),
        ("A.TXT", b"other".to_vec()),
        ("sub/large", large.clone()),
        ("sub/empty", vec![]),
        ("sub/proc", b"1234".to_vec()),
        ("sub/a:b", b"x".to_vec()),
        ("sub/grown", b"12345".to_vec()),
        ("sub/shrunk", b"1".to_vec()),
    ];
    let session = GuestSession::new(false);
    let running = Guest {
        list: list(&[
            ("d", 4096, ""),
            ("f", 5, "a.txt"),
            ("f", 5, "A.TXT"),
            ("d", 4096, "sub"),
            ("f", large.len(), "sub/large"),
            ("f", 0, "sub/empty"),
            ("f", 0, "sub/proc"),
            ("f", 1, "sub/a:b"),
            ("f", 2, "sub/grown"),
            ("f", 3, "sub/shrunk"),
            ("l", 3, "sub/link"),
            ("p", 0, "sub/pipe"),
        ]),
        files: files
            .into_iter()
            .map(|(name, data)| (format!("/home/data/{name}"), Ok(data)))
            .collect(),
        ..Default::default()
    }
    .run(&session);
    assert_eq!(
        session.copy(request("/home/data/", folder.path())).unwrap(),
        1
    );
    let status = wait(&session);
    assert_eq!((status.error, status.skipped), (None, 2));
    assert_eq!((status.files, status.done_files), (8, 8));
    assert_eq!(status.copied, large.len() as u64 + 5 + 5 + 4 + 1 + 2 + 1);
    assert_eq!(status.total, status.copied);
    let target = status.target.unwrap();
    assert!(target.ends_with("data (1)"), "{target:?}");
    let mut expected = vec![
        "A (1).TXT 5".to_owned(),
        "a.txt 5".into(),
        "sub/".into(),
        "sub/a_b 1".into(),
        "sub/empty 0".into(),
        "sub/grown 2".into(),
        format!("sub/large {}", large.len()),
        "sub/proc 4".into(),
        "sub/shrunk 1".into(),
    ];
    expected.sort();
    assert_eq!(tree(&target), expected);
    let copy = target.join("sub/large");
    assert!(fs::read(&copy).unwrap() == large);
    let modified = fs::metadata(copy).unwrap().modified().unwrap();
    let expected = UNIX_EPOCH + Duration::from_millis(1_600_000_000_500);
    assert_eq!(modified, expected);
    let guest = running.stop();
    assert!(guest.open.is_empty(), "every file is closed");
    assert!(guest.log[0].starts_with("find -H /home/data -printf"));
}

#[test]
fn nothing_leaves_the_folder() {
    let outer = tempfile::tempdir().unwrap();
    let folder = outer.path().join("in");
    fs::create_dir(&folder).unwrap();
    let paths = [
        "../x",
        "sub/../../x",
        "sub/..",
        "/x",
        "missing/x",
        "sub/C:\\x",
        "sub/",
        "sub//x",
    ];
    let mut entries = vec![("d", 0, ""), ("d", 0, "sub"), ("d", 0, "..")];
    entries.extend(paths.map(|path| ("f", 1, path)));
    let session = GuestSession::new(false);
    let files = paths.map(|path| (format!("/data/{path}"), Ok(b"x".to_vec())));
    let _running = Guest {
        list: list(&entries),
        files: files.into(),
        ..Default::default()
    }
    .run(&session);
    session.copy(request("/data", &folder)).unwrap();
    let error = wait(&session).error.unwrap();
    assert!(error.contains("Copied 2, but 7 are missing"), "{error}");
    assert!(error.contains("The name is not valid"), "{error}");
    let expected = [
        "in/",
        "in/data/",
        "in/data/sub/",
        "in/data/sub/C__x 1",
        "in/data/x 1",
    ];
    assert_eq!(tree(outer.path()), expected);
}

#[test]
fn reports_what_is_missing() {
    let denied = "failed to open file '/data/b' (mode: 'r'): Permission denied";
    let folder = tempfile::tempdir().unwrap();
    let copy = |guest: Guest, windows| {
        let session = GuestSession::new(windows);
        let _running = guest.run(&session);
        let path = if windows { "C:\\data" } else { "/data" };
        session.copy(request(path, folder.path())).unwrap();
        wait(&session).error.unwrap_or_default()
    };
    let files = || {
        Files::from([
            ("/data/a".into(), Ok(b"a".to_vec())),
            ("/data/b".into(), Err(denied)),
        ])
    };
    let error = copy(
        Guest {
            list: list(&[("d", 0, ""), ("f", 1, "a"), ("f", 1, "b")]),
            files: files(),
            ..Default::default()
        },
        false,
    );
    assert!(error.starts_with("Copied 1, but one is missing. /data/b: failed"));
    assert!(error.ends_with(SELINUX_HINT), "{error}");
    assert_eq!(tree(folder.path()), ["data/", "data/a 1"]);

    // The list has errors of its own.
    let error = copy(
        Guest {
            errors: "find: '/data': No such file or directory\n",
            ..Default::default()
        },
        false,
    );
    assert_eq!(error, "'/data': No such file or directory");
    let error = copy(Guest::default(), true);
    assert_eq!(error, "C:\\data: The guest found nothing");
    let pipe = Guest {
        list: list(&[("p", 0, "")]),
        ..Default::default()
    };
    assert!(copy(pipe, false).contains("neither a file nor a folder"));
    for list in [&b"f\x001\0"[..], b"f", b"f\0x\x001\0a\0", b"\0\0"] {
        let guest = Guest {
            list: list.into(),
            ..Default::default()
        };
        assert!(copy(guest, false).contains("invalid list"), "{list:?}");
    }
    let stopped = Guest {
        list: list(&[("d", 0, ""), ("f", 1, "a")]),
        exit: 1,
        ..Default::default()
    };
    assert!(copy(stopped, false).contains("stopped listing"));
    // Windows opens every path as it is, also a long one.
    let long = "long".repeat(80);
    let inside = Guest {
        list: format!("d\x000\x001\0\0f\x001\x001\0{long}.\0").into(),
        files: [(
            format!(r"\\?\C:\data\{long}."),
            Err("cannot open '\\\\?\\C:\\data'"),
        )]
        .into(),
        ..Default::default()
    };
    let error = copy(inside, true);
    assert!(error.contains(r": cannot open 'C:\data'"), "{error}");
    // More than there is room for.
    let huge = Guest {
        list: list(&[("f", usize::MAX / 2, "")]),
        ..Default::default()
    };
    assert!(copy(huge, false).contains("but the drive only has"));
    let hostile = Guest {
        list: list(&[("d", 0, ""), ("f", 1, "a")]),
        files: files(),
        hostile: true,
        ..Default::default()
    };
    let error = copy(hostile, false);
    assert_eq!(error, "/data/a: The guest agent sent an invalid answer");
    assert_eq!(
        tree(folder.path()),
        ["data (1)/", "data (2)/", "data/", "data/a 1"]
    );
}

#[test]
fn incomplete_files_go_away() {
    let folder = tempfile::tempdir().unwrap();
    let session = GuestSession::new(false);
    let size = 8 * PART as usize;
    let running = Guest {
        list: list(&[("f", size, "")]),
        files: [("/data".into(), Ok(vec![1; size]))].into(),
        reads_left: Some(4),
        ..Default::default()
    }
    .run(&session);
    session.copy(request("/data", folder.path())).unwrap();
    assert!(
        session.copy(request("/data", folder.path())).is_err() || session.copy_status().finished
    );
    let status = wait(&session);
    assert_eq!(
        status.error.unwrap(),
        "The guest stopped or restarted first"
    );
    assert!(status.copied > 0);
    assert!(tree(folder.path()).is_empty());
    drop(running.stop());

    // Nobody answers now.
    let job = session.copy(request("/data", folder.path())).unwrap();
    let status = wait(&session);
    assert!(status.job == job && status.error.is_some());
    assert_eq!(
        status.before.unwrap(),
        "The guest stopped or restarted first"
    );
}

#[test]
fn a_copy_can_be_canceled() {
    let folder = tempfile::tempdir().unwrap();
    let session = GuestSession::new(false);
    let _running = Guest {
        endless: true,
        ..Default::default()
    }
    .run(&session);
    session.copy(request("/data", folder.path())).unwrap();
    // It has to stop the command that lists the files, at first kindly.
    session.cancel_copy();
    assert_eq!(wait(&session).error.unwrap(), "Canceled");
}

fn result(session: &GuestSession, id: u64) -> Result<ExecResult> {
    let started = Instant::now();
    loop {
        if let Some(result) = session.exec_result(id)? {
            return Ok(result);
        }
        assert!(started.elapsed() < Duration::from_secs(20));
    }
}

#[test]
fn runs_commands() {
    let session = GuestSession::new(false);
    let command = |parts: &[&str]| parts.iter().map(|p| p.to_string()).collect::<Vec<_>>();
    for bad in [&[][..], &[""], &["a", "b\0"]] {
        assert!(session.exec(command(bad)).is_err());
    }
    let running = Guest {
        list: vec![0, 255, b'x'],
        errors: "warning",
        exit: 0xC000_013A,
        ..Default::default()
    }
    .run(&session);
    let id = session.exec(command(&["ls", "-l", "a b"])).unwrap();
    let ended = result(&session, id).unwrap();
    assert_eq!(ended.exit_code as u32, 0xC000_013A);
    assert_eq!(ended.stdout, [0, 255, b'x']);
    assert_eq!(
        (&ended.stderr[..], ended.truncated),
        (&b"warning"[..], false)
    );
    assert!(session.exec_result(id).is_err(), "it is only there once");
    assert_eq!(running.stop().log, ["setsid -- ls -l a b"]);

    let running = Guest {
        endless: true,
        ..Default::default()
    }
    .run(&session);
    let id = session.exec(command(&["sleep", "infinity"])).unwrap();
    assert_eq!(session.exec_result(id).unwrap(), None);
    session.cancel_exec(id);
    assert_eq!(result(&session, id).unwrap().exit_code, 128 + 9);
    let log = running.stop().log;
    assert_eq!(log[1], "sh -c kill -TERM -7 || kill -TERM 7");
    assert_eq!(log[2], "sh -c kill -KILL -7 || kill -KILL 7");

    let id = session.exec(command(&["ls"])).unwrap();
    let error = result(&session, id).unwrap_err().to_string();
    assert_eq!(error, "The guest stopped or restarted first");

    for (windows, reason) in [(true, LOST_OUTPUT), (false, SILENT)] {
        let session = GuestSession::new(windows);
        let _running = Guest {
            loses: true,
            ..Default::default()
        }
        .run(&session);
        let id = session.exec(command(&["dir"])).unwrap();
        let error = result(&session, id).unwrap_err().to_string();
        assert!(error.starts_with(reason), "{error}");
    }
}

#[test]
fn sources() {
    let parse = |path, windows| {
        Source::new(path, windows)
            .map(|source| format!("{} {}", source.path, source.name))
            .map_err(|error| error.to_string())
    };
    for (path, windows, expected) in [
        ("/home/me/a b", false, "/home/me/a b a b"),
        ("/data//", false, "/data data"),
        ("/a\\b", false, "/a\\b a\\b"),
        ("C:/Users/me", true, "C:\\Users\\me me"),
        ("d:\\x\\", true, "d:\\x x"),
        ("\\\\server\\share\\x", true, "\\\\server\\share\\x x"),
        (r"C:\a\.\b\\..\..\..\c.", true, r"C:\c. c."),
        (r"\\?\C:\a", true, r"C:\a a"),
        (r"\\?\UNC\server\share\x", true, r"\\server\share\x x"),
    ] {
        assert_eq!(parse(path, windows).unwrap(), expected);
    }
    for (path, windows, expected) in [
        ("", false, "not a whole path"),
        ("a", false, "not a whole path"),
        ("~/a", false, "runs as root"),
        ("/", false, "not a whole drive"),
        ("/a/..", false, "not a whole drive"),
        ("/a/./", false, "not a whole drive"),
        ("/a\0b", false, "NUL"),
        ("C:\\", true, "not a whole drive"),
        ("C:", true, "not a whole path"),
        ("C:x", true, "not a whole path"),
        ("é:\\x", true, "not a whole path"),
        ("\\\\", true, "not a whole drive"),
        ("/home", true, "not a whole path"),
    ] {
        let error = parse(path, windows).unwrap_err();
        assert!(error.contains(expected), "{path}: {error}");
    }
}

#[test]
fn names() {
    for (name, expected) in [
        ("a.txt", Some("a.txt")),
        ("", None),
        (".", None),
        ("..", None),
        ("...", Some("___")),
        ("a. .", Some("a___")),
        ("a:b\\c/d\"<>|?*\n", Some("a_b_c_d_______")),
        ("con", Some("_con")),
        ("Con .tar.gz", Some("_Con .tar.gz")),
        ("COM1.txt", Some("_COM1.txt")),
        ("lpt²", Some("_lpt²")),
        ("CONIN$", Some("_CONIN$")),
        ("COM", Some("COM")),
        ("COM10", Some("COM10")),
        ("console", Some("console")),
        (".bashrc", Some(".bashrc")),
        ("ä😀", Some("ä😀")),
    ] {
        assert_eq!(host_name(name).as_deref(), expected, "{name:?}");
    }
    // Windows really creates each of them under this name.
    let folder = tempfile::tempdir().unwrap();
    let folder = fs::canonicalize(folder.path()).unwrap();
    for name in ["a. .", "NUL", "a:b", "COM1.txt"] {
        let name = host_name(name).unwrap();
        fs::write(folder.join(&name), "x").unwrap();
        assert!(tree(&folder).contains(&format!("{name} 1")), "{name}");
    }
    let taken = |name| {
        let path = place(&folder, name, |path| File::create_new(path).map(drop)).unwrap();
        path.file_name().unwrap().to_str().unwrap().to_owned()
    };
    assert_eq!(
        [taken("x.tar.gz"), taken("X.tar.gz")],
        ["x.tar.gz", "X.tar (1).gz"]
    );
    assert_eq!([taken(".rc"), taken(".rc")], [".rc", ".rc (1)"]);
    // A file that exists stays as it is.
    fs::write(folder.join("new"), "new").unwrap();
    fs::write(folder.join("old"), "old").unwrap();
    let error = rename(&folder.join("new"), &folder.join("old")).unwrap_err();
    assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
    assert_eq!(fs::read(folder.join("old")).unwrap(), b"old");
}

#[test]
fn lists() {
    let output = b"d\x004096\x001700000000.1234567890\0\0f\x003\x00-5.0\0a\nb\0f\x001\x001\0\xff\0";
    let found = entries(output, false).unwrap();
    let modified = UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_789);
    let [Ok(root), Ok(file), Err(error)] = &found[..] else {
        panic!("{found:?}");
    };
    assert_eq!((root.kind, root.modified), (Kind::Folder, Some(modified)));
    // Before 1970.
    assert_eq!((file.kind, file.modified), (Kind::File, None));
    assert_eq!((file.size, &file.path[..]), (3, "a\nb"));
    assert!(error.contains("not Unicode"));
    assert_eq!(entries(b"", false).unwrap(), []);
    // The ticks of .NET for the first second of 2024.
    let found = entries(b"f\x001\x00638396640000000000\0a\0", true).unwrap();
    let modified = UNIX_EPOCH + Duration::from_secs(1_704_067_200);
    assert_eq!(found[0].as_ref().unwrap().modified, Some(modified));
    assert_eq!(time("1", true), None);
    assert_eq!(time("99999999999999999999", false), None);
}

#[test]
fn hints() {
    let linux = GuestSession::new(false);
    let refused = |text: &str| Failure::Refused(text.into());
    for text in [
        "Command guest-exec has been disabled: the command is not allowed",
        "The command guest-exec has not been found",
    ] {
        assert!(linux.explain(&refused(text)).ends_with(DISABLED_HINT));
    }
    assert_eq!(linux.explain(&refused("No such file.")), "No such file.");
    let windows = GuestSession::new(true);
    let denied = refused("Permission denied");
    assert_eq!(windows.explain(&denied), "Permission denied");
    let silent = Failure::Gone("The guest agent is not running".into());
    assert!(linux.explain(&silent).ends_with(MISSING_HINT));
    assert!(windows.explain(&silent).ends_with(MISSING_HINT_WINDOWS));
}

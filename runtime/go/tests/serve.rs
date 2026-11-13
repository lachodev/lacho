//! A plain `net/http` program, compiled by the Go runtime and served by the host.

use std::{collections::HashMap, path::Path, sync::Arc};

use lacho_builder::SourceBuilder;
use lacho_core::builder::{BuildRequest, Builder};
use lacho_go::{GoConfig, GoLanguage};

fn tmp(name: &str) -> std::path::PathBuf {
    let d = std::env::temp_dir().join(format!(
        "lacho-go-{name}-{}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn write(root: &Path, files: &[(&str, &str)]) {
    for (name, body) in files {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, body).unwrap();
    }
}

#[tokio::test]
async fn go_stays_off_until_configured() {
    let root = tmp("off");
    write(&root, &[("go.mod", "module example.com/off\n\ngo 1.24\n")]);
    let stage = tmp("off-stage");
    let env = HashMap::new();
    let cache = tmp("off-cache");
    let err = SourceBuilder::new(cache.clone())
        .language(Arc::new(GoLanguage::new(cache, None)))
        .build(BuildRequest {
            org_id: "o",
            app_id: "off",
            deploy_id: "d",
            project_root: &root,
            stage: &stage,
            env: &env,
            server: None,
            ui: None,
            on_log: None,
        })
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("does not build Go guests"),
        "{err}"
    );
}

#[tokio::test]
async fn a_go_http_server_answers_a_request() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/fixtures/go-app");
    let stage = tmp("go-stage");
    let env = HashMap::new();
    let cache = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("builder-go");
    let out = SourceBuilder::new(cache.clone())
        .language(Arc::new(GoLanguage::new(cache, Some(GoConfig::default()))))
        .build(BuildRequest {
            org_id: "o",
            app_id: "go-app",
            deploy_id: "d",
            project_root: &fixture,
            stage: &stage,
            env: &env,
            server: None,
            ui: None,
            on_log: None,
        })
        .await
        .unwrap();
    assert!(out.log.contains("go: guest.wasm"), "{out:?}");
    let wasm = std::fs::read(stage.join("guest.wasm")).unwrap();
    assert_eq!(&wasm[..4], b"\0asm");

    let root = tmp("go-run");
    let rt = lacho_runtime::Runtime::new(lacho_runtime::RuntimeConfig {
        data_root: root.join("data"),
        max_instances: 2,
        warm_max: 2,
        host_memory_bytes: None,
        defaults: lacho_runtime::EffectiveLimits::builtin_defaults(),
        egress: lacho_runtime::EgressConfig::default(),
        addon_wasm: HashMap::new(),
        module_cache: None,
    })
    .unwrap();
    rt.bind_app("go-app", "org").unwrap();
    rt.deploy(
        "go-app",
        "d1",
        &stage,
        &lacho_runtime::DeployOptions::default(),
    )
    .unwrap();
    let snap = root.join("data/org/go-app/image/guest.snap");
    assert!(
        snap.is_file(),
        "deploy must boot the guest and write a snapshot, missing {}",
        snap.display()
    );
    let started = std::time::Instant::now();
    let reply = rt
        .serve(
            "go-app",
            lacho_runtime::Request {
                method: "GET".into(),
                path: "/".into(),
                query: String::new(),
                headers: vec![("host".into(), "go-app.test".into())],
                body: vec![],
            },
        )
        .unwrap();
    assert_eq!(
        reply.status,
        200,
        "{}",
        String::from_utf8_lossy(&reply.body)
    );
    assert_eq!(reply.body, b"hello");
    assert!(
        started.elapsed() < std::time::Duration::from_millis(500),
        "first request after deploy took {:?}; must restore, not _start",
        started.elapsed()
    );
    let started = std::time::Instant::now();
    let reply = rt
        .serve(
            "go-app",
            lacho_runtime::Request {
                method: "GET".into(),
                path: "/".into(),
                query: String::new(),
                headers: vec![("host".into(), "go-app.test".into())],
                body: vec![],
            },
        )
        .unwrap();
    assert_eq!(reply.body, b"hello");
    assert!(
        started.elapsed() < std::time::Duration::from_millis(20),
        "warm request took {:?}; poll_oneoff clock must not run out",
        started.elapsed()
    );
    rt.shutdown();
}

#[tokio::test]
async fn a_gin_app_serves_react_postgres_sqlite_and_valkey() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/fixtures/gin-app");
    let stage = tmp("gin-stage");
    let env = HashMap::new();
    let cache = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("builder-gin");
    let out = SourceBuilder::new(cache.clone())
        .language(Arc::new(GoLanguage::new(cache, Some(GoConfig::default()))))
        .build(BuildRequest {
            org_id: "o",
            app_id: "gin-app",
            deploy_id: "d",
            project_root: &fixture,
            stage: &stage,
            env: &env,
            server: None,
            ui: None,
            on_log: None,
        })
        .await
        .unwrap();
    assert!(out.log.contains("ui: web/"), "{out:?}");
    assert!(out.log.contains("go: guest.wasm"), "{out:?}");
    assert!(out.options.spa);
    assert_eq!(out.options.guest_prefixes, vec!["/api".to_string()]);
    let html = std::fs::read_to_string(stage.join("static/index.html")).unwrap();
    assert!(html.contains("Notes"), "{html}");
    let mut bundle = String::new();
    for entry in std::fs::read_dir(stage.join("static")).unwrap().flatten() {
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("js")
            || path.to_string_lossy().contains("assets")
        {
            if path.is_dir() {
                for file in std::fs::read_dir(&path).unwrap().flatten() {
                    let text = std::fs::read_to_string(file.path()).unwrap_or_default();
                    if text.contains("/api/pg/notes") {
                        bundle = text;
                    }
                }
            }
        }
    }
    assert!(
        bundle.contains("/api/pg/notes"),
        "built react bundle does not call /api/pg/notes"
    );

    let toolchain = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.toolchain");
    let mut addons = HashMap::new();
    for kind in ["sqlite", "valkey", "postgres"] {
        let path = toolchain.join(format!("lacho-{kind}.wasm"));
        assert!(path.is_file(), "missing {}", path.display());
        addons.insert(kind.to_string(), path);
    }
    let root = tmp("gin-run");
    let rt = lacho_runtime::Runtime::new(lacho_runtime::RuntimeConfig {
        data_root: root.join("data"),
        max_instances: 2,
        warm_max: 2,
        host_memory_bytes: None,
        defaults: lacho_runtime::EffectiveLimits::builtin_defaults(),
        egress: lacho_runtime::EgressConfig::default(),
        addon_wasm: addons,
        module_cache: Some(std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("addon-modules")),
    })
    .unwrap();
    rt.bind_app("gin-app", "org").unwrap();
    rt.deploy("gin-app", "d1", &stage, &out.options).unwrap();
    rt.set_policy(
        "gin-app",
        &lacho_runtime::AppLimits {
            addons: Some(
                ["sqlite", "valkey", "postgres"]
                    .into_iter()
                    .map(lacho_runtime::AddonSpec::new)
                    .collect(),
            ),
            ..Default::default()
        },
    )
    .unwrap();

    let serve = |method: &str, path: &str, body: &str| {
        let reply = rt
            .serve(
                "gin-app",
                lacho_runtime::Request {
                    method: method.into(),
                    path: path.into(),
                    query: String::new(),
                    headers: vec![("host".into(), "gin-app.test".into())],
                    body: body.as_bytes().to_vec(),
                },
            )
            .unwrap_or_else(|e| panic!("{method} {path}: {e}"));
        (
            reply.status,
            String::from_utf8_lossy(&reply.body).into_owned(),
        )
    };

    assert_eq!(serve("POST", "/api/notes", "first").0, 200, "{}", serve("POST", "/api/notes", "first").1);
    let (status, body) = serve("POST", "/api/notes", "second");
    assert_eq!(status, 200, "{body}");
    assert_eq!(serve("GET", "/api/notes", "").1, r#"["first","second"]"#);

    let (status, body) = serve("POST", "/api/pg/notes", "pg-one");
    assert_eq!((status, body.as_str()), (200, r#"{"id":1}"#), "{body}");
    let (status, body) = serve("POST", "/api/pg/notes", "pg-two");
    assert_eq!(status, 200, "{body}");
    assert_eq!(serve("GET", "/api/pg/notes", "").1, r#"["pg-one","pg-two"]"#);

    let (status, body) = serve("POST", "/api/kv/color", "blue");
    assert_eq!((status, body.as_str()), (200, "1"), "{body}");
    assert_eq!(serve("GET", "/api/kv/color", ""), (200, "blue".into()));
    let (status, body) = serve("POST", "/api/kv/color", "red");
    assert_eq!((status, body.as_str()), (200, "2"), "{body}");
    assert_eq!(serve("GET", "/api/kv/color", ""), (200, "red".into()));
    rt.shutdown();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_go_fetch_does_not_block_the_next_request() {
    let root = tmp("go-slow-src");
    write(
        &root,
        &[(
            "go.mod",
            "module example.com/slow\n\ngo 1.24\n",
        ),
        (
            "main.go",
            r#"package main

import (
	"io"
	"net"
	"net/http"
)

func main() {
	http.HandleFunc("/fast", func(w http.ResponseWriter, r *http.Request) {
		w.Write([]byte("ok"))
	})
	http.HandleFunc("/slow", func(w http.ResponseWriter, r *http.Request) {
		conn, err := net.Dial("tcp", "slow.test:80")
		if err != nil {
			http.Error(w, err.Error(), 502)
			return
		}
		defer conn.Close()
		req := "GET http://slow.test/ping HTTP/1.1\r\nhost: slow.test\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
		conn.Write([]byte(req))
		buf, _ := io.ReadAll(conn)
		w.Write(buf)
	})
	http.ListenAndServe(":8080", nil)
}
"#,
        )],
    );
    let stage = tmp("go-slow-stage");
    let env = HashMap::new();
    let cache = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("builder-go");
    let out = SourceBuilder::new(cache.clone())
        .language(Arc::new(GoLanguage::new(cache, Some(GoConfig::default()))))
        .build(BuildRequest {
            org_id: "o",
            app_id: "go-slow",
            deploy_id: "d",
            project_root: &root,
            stage: &stage,
            env: &env,
            server: None,
            ui: None,
            on_log: None,
        })
        .await
        .unwrap();
    assert!(out.log.contains("go: guest.wasm"), "{out:?}");
    let run = tmp("go-slow-run");
    let rt = lacho_runtime::Runtime::new(lacho_runtime::RuntimeConfig {
        data_root: run.join("data"),
        max_instances: 2,
        warm_max: 2,
        host_memory_bytes: None,
        defaults: lacho_runtime::EffectiveLimits::builtin_defaults(),
        egress: lacho_runtime::EgressConfig::default(),
        addon_wasm: HashMap::new(),
        module_cache: None,
    })
    .unwrap();
    rt.bind_app("go-slow", "org").unwrap();
    rt.deploy("go-slow", "d1", &stage, &out.options).unwrap();
    rt.register_origin(
        ["slow.test"],
        Arc::new(|_| {
            std::thread::sleep(std::time::Duration::from_millis(400));
            Ok((
                200,
                r#"{"content-type":"text/plain"}"#.into(),
                b"slow".to_vec(),
            ))
        }),
    );
    let hit = |rt: &lacho_runtime::Runtime, path: &str| {
        rt.serve(
            "go-slow",
            lacho_runtime::Request {
                method: "GET".into(),
                path: path.into(),
                query: String::new(),
                headers: vec![("host".into(), "go-slow.test".into())],
                body: vec![],
            },
        )
        .unwrap_or_else(|e| panic!("{path}: {e}"))
    };
    let warm = hit(&rt, "/fast");
    assert_eq!(warm.body, b"ok", "{}", String::from_utf8_lossy(&warm.body));
    let slow_rt = rt.clone();
    let slow = std::thread::spawn(move || hit(&slow_rt, "/slow"));
    std::thread::sleep(std::time::Duration::from_millis(80));
    let started = std::time::Instant::now();
    let fast = hit(&rt, "/fast");
    let waited = started.elapsed();
    assert_eq!(fast.body, b"ok", "{}", String::from_utf8_lossy(&fast.body));
    assert!(
        waited < std::time::Duration::from_millis(200),
        "fast request waited {waited:?} behind the slow fetch"
    );
    let slow = slow.join().unwrap();
    assert!(
        slow.body.windows(4).any(|w| w == b"slow"),
        "{}",
        String::from_utf8_lossy(&slow.body)
    );
    rt.shutdown();
}

#[tokio::test]
async fn a_go_file_walk_does_not_park_per_stat() {
    let root = tmp("go-walk-src");
    write(
        &root,
        &[
            ("go.mod", "module example.com/walk\n\ngo 1.24\n"),
            (
                "main.go",
				r#"package main

import (
	"fmt"
	"net/http"
	"os"
)

func main() {
	http.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) {
		n := 0
		for i := 0; i < 60; i++ {
			b, err := os.ReadFile(fmt.Sprintf("/data/assets/f%d.txt", i))
			if err != nil {
				http.Error(w, err.Error(), 500)
				return
			}
			n += len(b)
		}
		fmt.Fprintf(w, "%d", n)
	})
	http.ListenAndServe(":8080", nil)
}
"#,
            ),
        ],
    );
    let (stage, log) = build_go("go-walk", &root, None).await;
    assert!(log.contains("go: guest.wasm"), "{log}");
    let run = tmp("go-walk-run");
    let rt = lacho_runtime::Runtime::new(lacho_runtime::RuntimeConfig {
        data_root: run.join("data"),
        max_instances: 2,
        warm_max: 2,
        host_memory_bytes: None,
        defaults: lacho_runtime::EffectiveLimits::builtin_defaults(),
        egress: lacho_runtime::EgressConfig::default(),
        addon_wasm: HashMap::new(),
        module_cache: None,
    })
    .unwrap();
    rt.bind_app("go-walk", "org").unwrap();
    rt.deploy(
        "go-walk",
        "d1",
        &stage,
        &lacho_runtime::DeployOptions::default(),
    )
    .unwrap();
    let assets = run.join("data/org/go-walk/files/assets");
    std::fs::create_dir_all(&assets).unwrap();
    let mut want = 0usize;
    for i in 0..60 {
        let body = format!("asset-{i}");
        want += body.len();
        std::fs::write(assets.join(format!("f{i}.txt")), body).unwrap();
    }
    let hit = || {
        rt.serve(
            "go-walk",
            lacho_runtime::Request {
                method: "GET".into(),
                path: "/".into(),
                query: String::new(),
                headers: vec![("host".into(), "go-walk.test".into())],
                body: vec![],
            },
        )
        .unwrap()
    };
    let first = hit();
    assert_eq!(first.status, 200, "{}", String::from_utf8_lossy(&first.body));
    assert_eq!(first.body, want.to_string().as_bytes());
    let started = std::time::Instant::now();
    let second = hit();
    let elapsed = started.elapsed();
    rt.shutdown();
    assert_eq!(second.body, first.body);
    assert!(
        elapsed < std::time::Duration::from_millis(20),
        "warm file walk took {elapsed:?}; in-process reads must not park per file"
    );
}

#[tokio::test]
async fn a_slow_go_file_does_not_block_the_next_request() {
    overlap(
        "go-file",
        r#"package main

import (
	"net/http"
	"os"
)

func main() {
	http.HandleFunc("/fast", func(w http.ResponseWriter, r *http.Request) {
		w.Write([]byte("ok"))
	})
	http.HandleFunc("/file", func(w http.ResponseWriter, r *http.Request) {
		b, err := os.ReadFile("/data/slow.txt")
		if err != nil {
			w.Write([]byte(err.Error()))
			return
		}
		w.Write(b)
	})
	http.ListenAndServe(":8080", nil)
}
"#,
        "/file",
        b"slow-file",
        true,
    )
    .await;
}

#[tokio::test]
async fn a_slow_go_sqlite_does_not_block_the_next_request() {
    overlap(
        "go-db",
        r#"package main

import (
	"net"
	"net/http"
)

//go:wasmimport lacho_host sqlite_exec
func lachoSQLite(sql *byte, sqlLen int32, params *byte, paramsLen int32, out *byte, outCap int32, nOut *int32) int32

//go:wasmimport lacho_host io_poll
func lachoIOPoll(id int32, out *byte, outCap int32, nOut *int32) int32

func main() {
	http.HandleFunc("/fast", func(w http.ResponseWriter, r *http.Request) {
		w.Write([]byte("ok"))
	})
	http.HandleFunc("/db", func(w http.ResponseWriter, r *http.Request) {
		sql := []byte("SELECT 1")
		out := make([]byte, 256)
		scratch := byte(0)
		var n int32
		rc := lachoSQLite(&sql[0], int32(len(sql)), &scratch, 0, &out[0], int32(len(out)), &n)
		if rc == 3 {
			id := n
			for {
				rc = lachoIOPoll(id, &out[0], int32(len(out)), &n)
				if rc != 3 {
					break
				}
				<-net.RegisterIo(id)
			}
		}
		w.Write([]byte("done"))
	})
	http.ListenAndServe(":8080", nil)
}
"#,
        "/db",
        b"done",
        false,
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_slow_go_metadata_and_a_second_message_do_not_block() {
    let root = tmp("go-meta-src");
    write(
        &root,
        &[
            ("go.mod", "module example.com/meta\n\ngo 1.24\n"),
            (
                "main.go",
                r#"package main

import (
	"net"
	"net/http"
	"os"
	"strconv"
	"strings"
)

func main() {
	http.HandleFunc("/fast", func(w http.ResponseWriter, r *http.Request) {
		w.Write([]byte("ok"))
	})
	http.HandleFunc("/stat", func(w http.ResponseWriter, r *http.Request) {
		info, err := os.Stat("/data/slow.txt")
		if err != nil {
			http.Error(w, err.Error(), 500)
			return
		}
		if info.IsDir() {
			http.Error(w, "dir", 500)
			return
		}
		w.Write([]byte("file"))
	})
	http.HandleFunc("/open", func(w http.ResponseWriter, r *http.Request) {
		f, err := os.Open("/data/slow.txt")
		if err != nil {
			http.Error(w, err.Error(), 500)
			return
		}
		f.Close()
		w.Write([]byte("open"))
	})
	http.HandleFunc("/dir", func(w http.ResponseWriter, r *http.Request) {
		ents, err := os.ReadDir("/data")
		if err != nil {
			http.Error(w, err.Error(), 500)
			return
		}
		for _, ent := range ents {
			if ent.Name() == "slow.txt" {
				w.Write([]byte("listed"))
				return
			}
		}
		http.Error(w, "missing", 500)
	})
	http.HandleFunc("/ren", func(w http.ResponseWriter, r *http.Request) {
		if err := os.Rename("/data/slow.txt", "/data/moved.txt"); err != nil {
			http.Error(w, err.Error(), 500)
			return
		}
		w.Write([]byte("renamed"))
	})
	http.HandleFunc("/del", func(w http.ResponseWriter, r *http.Request) {
		if err := os.WriteFile("/data/doomed.txt", []byte("x"), 0o644); err != nil {
			http.Error(w, err.Error(), 500)
			return
		}
		if err := os.Remove("/data/doomed.txt"); err != nil {
			http.Error(w, err.Error(), 500)
			return
		}
		w.Write([]byte("removed"))
	})
	http.HandleFunc("/twice", func(w http.ResponseWriter, r *http.Request) {
		conn, err := net.Dial("tcp", "127.0.0.1:80")
		if err != nil {
			http.Error(w, err.Error(), 502)
			return
		}
		defer conn.Close()
		first, err := oneRound(conn, "GET http://one.test/a HTTP/1.1\r\nhost: one.test\r\ncontent-length: 0\r\n\r\n")
		if err != nil {
			http.Error(w, err.Error(), 502)
			return
		}
		second, err := oneRound(conn, "GET http://two.test/b HTTP/1.1\r\nhost: two.test\r\ncontent-length: 0\r\n\r\n")
		if err != nil {
			http.Error(w, first+"\n--\n"+err.Error(), 502)
			return
		}
		w.Write([]byte(first + "\n--\n" + second))
	})
	http.ListenAndServe(":8080", nil)
}

func oneRound(conn net.Conn, req string) (string, error) {
	if _, err := conn.Write([]byte(req)); err != nil {
		return "", err
	}
	buf := make([]byte, 0, 1024)
	tmp := make([]byte, 512)
	for {
		n, err := conn.Read(tmp)
		if n > 0 {
			buf = append(buf, tmp[:n]...)
		}
		if body, ok := httpBody(buf); ok {
			return body, nil
		}
		if err != nil {
			return string(buf), err
		}
	}
}

func httpBody(buf []byte) (string, bool) {
	text := string(buf)
	i := strings.Index(text, "\r\n\r\n")
	if i < 0 {
		return "", false
	}
	head, body := text[:i], text[i+4:]
	nlen := -1
	for _, line := range strings.Split(head, "\r\n") {
		if strings.HasPrefix(strings.ToLower(line), "content-length:") {
			nlen, _ = strconv.Atoi(strings.TrimSpace(line[len("content-length:"):]))
		}
	}
	if nlen < 0 || len(body) < nlen {
		return "", false
	}
	return body[:nlen], true
}
"#,
            ),
        ],
    );
    let stage = tmp("go-meta-stage");
    let env = HashMap::new();
    let cache = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("builder-go");
    let out = SourceBuilder::new(cache.clone())
        .language(Arc::new(GoLanguage::new(cache, Some(GoConfig::default()))))
        .build(BuildRequest {
            org_id: "o",
            app_id: "go-meta",
            deploy_id: "d",
            project_root: &root,
            stage: &stage,
            env: &env,
            server: None,
            ui: None,
            on_log: None,
        })
        .await
        .unwrap();
    let run = tmp("go-meta-run");
    let rt = lacho_runtime::Runtime::new(lacho_runtime::RuntimeConfig {
        data_root: run.join("data"),
        max_instances: 2,
        warm_max: 2,
        host_memory_bytes: None,
        defaults: lacho_runtime::EffectiveLimits::builtin_defaults(),
        egress: lacho_runtime::EgressConfig::default(),
        addon_wasm: HashMap::new(),
        module_cache: None,
    })
    .unwrap();
    rt.bind_app("go-meta", "org").unwrap();
    rt.deploy("go-meta", "d1", &stage, &out.options).unwrap();
    rt.register_origin(
        ["one.test", "two.test"],
        Arc::new(|req| Ok((200, "{}".into(), req.url.clone().into_bytes()))),
    );
    let files = run.join("data/org/go-meta/files");
    std::fs::create_dir_all(&files).unwrap();
    std::fs::write(files.join("slow.txt"), b"slow-file").unwrap();
    let hit = |path: &str| {
        rt.serve(
            "go-meta",
            lacho_runtime::Request {
                method: "GET".into(),
                path: path.into(),
                query: String::new(),
                headers: vec![("host".into(), "go-meta.test".into())],
                body: vec![],
            },
        )
        .unwrap_or_else(|e| panic!("{path}: {e}"))
    };
    assert_eq!(hit("/fast").body, b"ok");
    rt.set_background_io_delay("go-meta", std::time::Duration::from_millis(400));
    for (path, want) in [
        ("/stat", &b"file"[..]),
        ("/open", b"open"),
        ("/dir", b"listed"),
        ("/ren", b"renamed"),
        ("/del", b"removed"),
    ] {
        let started = std::time::Instant::now();
        let slow_rt = rt.clone();
        let slow_path = path.to_string();
        let slow = std::thread::spawn(move || {
            slow_rt
                .serve(
                    "go-meta",
                    lacho_runtime::Request {
                        method: "GET".into(),
                        path: slow_path,
                        query: String::new(),
                        headers: vec![("host".into(), "go-meta.test".into())],
                        body: vec![],
                    },
                )
                .unwrap()
        });
        std::thread::sleep(std::time::Duration::from_millis(80));
        let fast_at = std::time::Instant::now();
        let fast = hit("/fast");
        assert_eq!(fast.body, b"ok", "{path}");
        assert!(
            fast_at.elapsed() < std::time::Duration::from_millis(200),
            "{path} blocked the next request for {:?}",
            fast_at.elapsed()
        );
        let slow = slow.join().unwrap();
        assert!(
            started.elapsed() >= std::time::Duration::from_millis(300),
            "{path} returned in {:?}",
            started.elapsed()
        );
        assert_eq!(slow.body, want, "{path}: {}", String::from_utf8_lossy(&slow.body));
    }
    let twice = hit("/twice");
    let body = String::from_utf8_lossy(&twice.body);
    let (first, second) = body.split_once("\n--\n").unwrap_or(("", &body));
    assert!(
        twice.status == 200 && first.contains("one.test") && second.contains("two.test"),
        "status {} body {body}",
        twice.status
    );
    rt.shutdown();
}

async fn overlap(app_id: &str, main: &str, path: &str, want: &[u8], write_file: bool) {
    let root = tmp(&format!("{app_id}-src"));
    write(
        &root,
        &[
            ("go.mod", "module example.com/slow\n\ngo 1.24\n"),
            ("main.go", main),
        ],
    );
    let stage = tmp(&format!("{app_id}-stage"));
    let env = HashMap::new();
    let cache = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("builder-go");
    let out = SourceBuilder::new(cache.clone())
        .language(Arc::new(GoLanguage::new(cache, Some(GoConfig::default()))))
        .build(BuildRequest {
            org_id: "o",
            app_id,
            deploy_id: "d",
            project_root: &root,
            stage: &stage,
            env: &env,
            server: None,
            ui: None,
            on_log: None,
        })
        .await
        .unwrap();
    let run = tmp(&format!("{app_id}-run"));
    let rt = lacho_runtime::Runtime::new(lacho_runtime::RuntimeConfig {
        data_root: run.join("data"),
        max_instances: 2,
        warm_max: 2,
        host_memory_bytes: None,
        defaults: lacho_runtime::EffectiveLimits::builtin_defaults(),
        egress: lacho_runtime::EgressConfig::default(),
        addon_wasm: HashMap::new(),
        module_cache: None,
    })
    .unwrap();
    rt.bind_app(app_id, "org").unwrap();
    rt.deploy(app_id, "d1", &stage, &out.options).unwrap();
    let app = app_id.to_string();
    let hit = |rt: &lacho_runtime::Runtime, app_id: &str, path: &str| {
        rt.serve(
            app_id,
            lacho_runtime::Request {
                method: "GET".into(),
                path: path.into(),
                query: String::new(),
                headers: vec![("host".into(), format!("{app_id}.test"))],
                body: vec![],
            },
        )
        .unwrap_or_else(|e| panic!("{path}: {e}"))
    };
    let warm = hit(&rt, &app, "/fast");
    assert_eq!(warm.body, b"ok", "{}", String::from_utf8_lossy(&warm.body));
    if write_file {
        let files = run.join(format!("data/org/{app_id}/files"));
        std::fs::create_dir_all(&files).unwrap();
        std::fs::write(files.join("slow.txt"), b"slow-file").unwrap();
    }
    rt.set_background_io_delay(app_id, std::time::Duration::from_millis(400));
    let slow_rt = rt.clone();
    let slow_app = app.clone();
    let slow_path = path.to_string();
    let started = std::time::Instant::now();
    let slow = std::thread::spawn(move || hit(&slow_rt, &slow_app, &slow_path));
    std::thread::sleep(std::time::Duration::from_millis(80));
    let fast_at = std::time::Instant::now();
    let fast = hit(&rt, &app, "/fast");
    let waited = fast_at.elapsed();
    assert_eq!(fast.body, b"ok", "{}", String::from_utf8_lossy(&fast.body));
    assert!(
        waited < std::time::Duration::from_millis(200),
        "fast request waited {waited:?} behind {path}"
    );
    let slow = slow.join().unwrap();
    assert!(
        started.elapsed() >= std::time::Duration::from_millis(300),
        "slow call returned in {:?} without waiting",
        started.elapsed()
    );
    assert_eq!(slow.body, want, "{}", String::from_utf8_lossy(&slow.body));
    rt.shutdown();
}

fn http_main(body: &str) -> String {
    format!(
        "package main\n\nimport \"net/http\"\n\nfunc main() {{\n\thttp.HandleFunc(\"/\", func(w http.ResponseWriter, r *http.Request) {{\n\t\tw.Write([]byte(\"{body}\"))\n\t}})\n\thttp.ListenAndServe(\":8080\", nil)\n}}\n"
    )
}

async fn build_go(name: &str, root: &Path, server: Option<&str>) -> (std::path::PathBuf, String) {
    let stage = tmp(&format!("{name}-stage"));
    let env = HashMap::new();
    let cache = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("builder-go-layout");
    let out = SourceBuilder::new(cache.clone())
        .language(Arc::new(GoLanguage::new(
            cache,
            Some(GoConfig::default()),
        )))
        .build(BuildRequest {
            org_id: "o",
            app_id: name,
            deploy_id: "d",
            project_root: root,
            stage: &stage,
            env: &env,
            server,
            ui: None,
            on_log: None,
        })
        .await
        .unwrap();
    (stage, out.log)
}

fn serve_body(stage: &Path, app: &str) -> Vec<u8> {
    let root = tmp(&format!("{app}-run"));
    let rt = lacho_runtime::Runtime::new(lacho_runtime::RuntimeConfig {
        data_root: root.join("data"),
        max_instances: 2,
        warm_max: 2,
        host_memory_bytes: None,
        defaults: lacho_runtime::EffectiveLimits::builtin_defaults(),
        egress: lacho_runtime::EgressConfig::default(),
        addon_wasm: HashMap::new(),
        module_cache: None,
    })
    .unwrap();
    rt.bind_app(app, "org").unwrap();
    rt.deploy(app, "d1", stage, &lacho_runtime::DeployOptions::default())
        .unwrap();
    let reply = rt
        .serve(
            app,
            lacho_runtime::Request {
                method: "GET".into(),
                path: "/".into(),
                query: String::new(),
                headers: vec![("host".into(), format!("{app}.test"))],
                body: vec![],
            },
        )
        .unwrap();
    rt.shutdown();
    assert_eq!(
        reply.status,
        200,
        "{}",
        String::from_utf8_lossy(&reply.body)
    );
    reply.body
}

#[tokio::test]
async fn a_go_sqlite_driver_uses_the_host() {
    let root = tmp("sqlite-driver");
    write(
        &root,
        &[
            (
                "go.mod",
                "module example.com/sqlguest\n\ngo 1.24\n\nrequire github.com/mattn/go-sqlite3 v1.14.24\n",
            ),
            (
                "main.go",
                r#"package main

import (
	"database/sql"
	"net/http"

	_ "github.com/mattn/go-sqlite3"
)

func main() {
	http.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) {
		db, err := sql.Open("sqlite3", "app.db")
		if err != nil {
			http.Error(w, err.Error(), 500)
			return
		}
		defer db.Close()
		if _, err = db.Exec(`CREATE TABLE IF NOT EXISTS notes (id INTEGER PRIMARY KEY, body TEXT)`); err != nil {
			http.Error(w, err.Error(), 500)
			return
		}
		res, err := db.Exec(`INSERT INTO notes (body) VALUES (?)`, "hi")
		if err != nil {
			http.Error(w, err.Error(), 500)
			return
		}
		id, err := res.LastInsertId()
		if err != nil {
			http.Error(w, err.Error(), 500)
			return
		}
		var body string
		if err = db.QueryRow(`SELECT body FROM notes WHERE id = ?`, id).Scan(&body); err != nil {
			http.Error(w, err.Error(), 500)
			return
		}
		w.Write([]byte(body))
	})
	http.ListenAndServe(":8080", nil)
}
"#,
            ),
        ],
    );
    let (stage, log) = build_go("sqlite-driver", &root, None).await;
    assert!(log.contains("go: guest.wasm"), "{log}");
    let wasm_addon = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.toolchain/lacho-sqlite.wasm");
    assert!(wasm_addon.is_file(), "missing {}", wasm_addon.display());
    let stage = stage.clone();
    let (first, second, elapsed) = std::thread::spawn(move || {
        let mut addons = HashMap::new();
        addons.insert("sqlite".to_string(), wasm_addon);
        let run = tmp("sqlite-driver-run");
        let rt = lacho_runtime::Runtime::new(lacho_runtime::RuntimeConfig {
            data_root: run.join("data"),
            max_instances: 2,
            warm_max: 2,
            host_memory_bytes: None,
            defaults: lacho_runtime::EffectiveLimits::builtin_defaults(),
            egress: lacho_runtime::EgressConfig::default(),
            addon_wasm: addons,
            module_cache: Some(
                std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("addon-modules-sqlite"),
            ),
        })
        .unwrap();
        rt.bind_app("sqlite-driver", "org").unwrap();
        rt.deploy(
            "sqlite-driver",
            "d1",
            &stage,
            &lacho_runtime::DeployOptions::default(),
        )
        .unwrap();
        rt.set_policy(
            "sqlite-driver",
            &lacho_runtime::AppLimits {
                addons: Some(
                    ["sqlite"]
                        .into_iter()
                        .map(lacho_runtime::AddonSpec::new)
                        .collect(),
                ),
                ..Default::default()
            },
        )
        .unwrap();
        let hit = || {
            rt.serve(
                "sqlite-driver",
                lacho_runtime::Request {
                    method: "GET".into(),
                    path: "/".into(),
                    query: String::new(),
                    headers: vec![("host".into(), "sqlite-driver.test".into())],
                    body: vec![],
                },
            )
            .unwrap()
        };
        let first = hit();
        let started = std::time::Instant::now();
        let second = hit();
        let elapsed = started.elapsed();
        rt.shutdown();
        (first, second, elapsed)
    })
    .join()
    .unwrap();
    assert_eq!(
        first.status, 200,
        "{}",
        String::from_utf8_lossy(&first.body)
    );
    assert_eq!(first.body, b"hi");
    assert_eq!(second.body, b"hi");
    assert!(
        elapsed < std::time::Duration::from_millis(80),
        "warm sqlite request took {elapsed:?}; queries must not park 150ms each"
    );
}

#[tokio::test]
async fn a_missing_embed_is_named() {
    let root = tmp("embed-miss");
    write(
        &root,
        &[
            ("go.mod", "module example.com/miss\n\ngo 1.24\n"),
            (
                "main.go",
                "package main\n\nimport _ \"embed\"\n\n//go:embed missing.txt\nvar f string\n\nfunc main() { _ = f }\n",
            ),
        ],
    );
    let stage = tmp("embed-miss-stage");
    let env = HashMap::new();
    let cache = tmp("embed-miss-cache");
    let err = SourceBuilder::new(cache.clone())
        .language(Arc::new(GoLanguage::new(cache, Some(GoConfig::default()))))
        .build(BuildRequest {
            org_id: "o",
            app_id: "embed-miss",
            deploy_id: "d",
            project_root: &root,
            stage: &stage,
            env: &env,
            server: None,
            ui: None,
            on_log: None,
        })
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("missing.txt"),
        "{err}"
    );
}

#[tokio::test]
async fn an_embed_builds_the_web_directory_and_minifies_the_sibling() {
    let root = tmp("embed-fill");
    write(
        &root,
        &[
            ("go.mod", "module example.com/embedapp\n\ngo 1.24\n"),
            (
                "main.go",
                r#"package main

import (
	"net/http"
	"strings"

	"example.com/embedapp/sdk"
	"example.com/embedapp/web"
)

func main() {
	http.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) {
		if !strings.Contains(sdk.Source(), "{{.BaseURL}}") {
			http.Error(w, sdk.Source(), 500)
			return
		}
		if _, err := web.Dist().ReadFile("dist/.vite/manifest.json"); err != nil {
			http.Error(w, err.Error(), 500)
			return
		}
		w.Write([]byte("packed"))
	})
	http.ListenAndServe(":8080", nil)
}
"#,
            ),
            (
                "web/embed.go",
                "package web\n\nimport \"embed\"\n\n//go:embed all:dist\nvar dist embed.FS\n\nfunc Dist() embed.FS { return dist }\n",
            ),
            (
                "web/index.html",
                "<!doctype html><html><body><script type=\"module\" src=\"/src/main.tsx\"></script></body></html>\n",
            ),
            (
                "web/vite.config.ts",
                "export default { build: { manifest: true, rollupOptions: { input: { app: path.resolve(__dirname, 'src/app.js') } } } }\n",
            ),
            ("web/src/app.js", "console.log(\"ok\")\n"),
            (
                "sdk/sdk.go",
                "package sdk\n\nimport _ \"embed\"\n\n//go:embed sdk.min.js\nvar source string\n\nfunc Source() string { return source }\n",
            ),
            (
                "sdk/sdk.js",
                "/* drop-me */\n((window) => {\n  window.host = \"{{.BaseURL}}\";\n})(window);\n",
            ),
        ],
    );
    let (stage, log) = build_go("embed-fill", &root, None).await;
    assert!(log.contains("go: embed web/dist"), "{log}");
    assert!(log.contains("go: embed sdk/sdk.min.js"), "{log}");
    assert_eq!(serve_body(&stage, "embed-fill"), b"packed");
}

#[tokio::test]
async fn a_command_named_after_the_module_is_the_program() {
    let root = tmp("cmd-hello");
    write(
        &root,
        &[
            ("go.mod", "module example.com/hello\n\ngo 1.24\n"),
            ("cmd/hello/main.go", &http_main("from-cmd")),
            ("cmd/tools/main.go", &http_main("tools")),
        ],
    );
    let (stage, log) = build_go("cmd-hello", &root, None).await;
    assert!(log.contains("go: guest.wasm (./cmd/hello,"), "{log}");
    assert_eq!(serve_body(&stage, "cmd-hello"), b"from-cmd");
}

#[tokio::test]
async fn server_points_at_one_command() {
    let root = tmp("cmd-pick");
    write(
        &root,
        &[
            ("go.mod", "module example.com/multi\n\ngo 1.24\n"),
            ("cmd/one/main.go", &http_main("one")),
            ("cmd/two/main.go", &http_main("two")),
        ],
    );
    let (stage, log) = build_go("cmd-pick", &root, Some("cmd/two")).await;
    assert!(log.contains("go: guest.wasm (./cmd/two,"), "{log}");
    assert_eq!(serve_body(&stage, "cmd-pick"), b"two");
}

#[tokio::test]
async fn several_commands_without_a_module_match_are_named() {
    let root = tmp("cmd-many");
    write(
        &root,
        &[
            ("go.mod", "module example.com/multi\n\ngo 1.24\n"),
            ("cmd/one/main.go", &http_main("one")),
            ("cmd/two/main.go", &http_main("two")),
        ],
    );
    let stage = tmp("cmd-many-stage");
    let env = HashMap::new();
    let cache = tmp("cmd-many-cache");
    let err = SourceBuilder::new(cache.clone())
        .language(Arc::new(GoLanguage::new(cache, Some(GoConfig::default()))))
        .build(BuildRequest {
            org_id: "o",
            app_id: "cmd-many",
            deploy_id: "d",
            project_root: &root,
            stage: &stage,
            env: &env,
            server: None,
            ui: None,
            on_log: None,
        })
        .await
        .unwrap_err();
    let err = err.to_string();
    assert!(err.contains("cmd/one"), "{err}");
    assert!(err.contains("cmd/two"), "{err}");
    assert!(err.contains("cmd/multi"), "{err}");
}

#[tokio::test]
async fn a_module_without_a_main_package_stops() {
    let root = tmp("cmd-none");
    write(
        &root,
        &[
            ("go.mod", "module example.com/lib\n\ngo 1.24\n"),
            ("lib.go", "package lib\n"),
        ],
    );
    let stage = tmp("cmd-none-stage");
    let env = HashMap::new();
    let cache = tmp("cmd-none-cache");
    let err = SourceBuilder::new(cache.clone())
        .language(Arc::new(GoLanguage::new(cache, Some(GoConfig::default()))))
        .build(BuildRequest {
            org_id: "o",
            app_id: "cmd-none",
            deploy_id: "d",
            project_root: &root,
            stage: &stage,
            env: &env,
            server: None,
            ui: None,
            on_log: None,
        })
        .await
        .unwrap_err();
    assert!(
        err.to_string().contains("has no main package"),
        "{err}"
    );
}

#[tokio::test]
async fn a_web_directory_still_compiles_the_module() {
    let root = tmp("web-and-go");
    write(
        &root,
        &[
            ("go.mod", "module example.com/paged\n\ngo 1.24\n"),
            ("cmd/paged/main.go", &http_main("from-guest")),
            ("web/index.html", "<!doctype html><title>shell</title>\n"),
        ],
    );
    let stage = tmp("web-and-go-stage");
    let env = HashMap::new();
    let cache = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("builder-go-layout");
    let out = SourceBuilder::new(cache.clone())
        .language(Arc::new(GoLanguage::new(cache, Some(GoConfig::default()))))
        .build(BuildRequest {
            org_id: "o",
            app_id: "paged",
            deploy_id: "d",
            project_root: &root,
            stage: &stage,
            env: &env,
            server: None,
            ui: Some("web"),
            on_log: None,
        })
        .await
        .unwrap();
    assert!(out.log.contains("go: guest.wasm"), "{}", out.log);
    assert!(!out.options.spa);
    assert!(
        !stage.join("static/index.html").is_file(),
        "static index.html would hide the guest"
    );
    assert_eq!(serve_body(&stage, "paged"), b"from-guest");
}

#[tokio::test]
async fn a_guest_loads_a_named_timezone() {
    let root = tmp("tz");
    write(
        &root,
        &[
            ("go.mod", "module example.com/tz\n\ngo 1.24\n"),
            (
                "main.go",
                r#"package main

import (
	"net/http"
	"time"
)

func main() {
	http.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) {
		loc, err := time.LoadLocation("Europe/Istanbul")
		if err != nil {
			http.Error(w, err.Error(), 500)
			return
		}
		w.Write([]byte(loc.String()))
	})
	http.ListenAndServe(":8080", nil)
}
"#,
            ),
        ],
    );
    let (stage, log) = build_go("tz", &root, None).await;
    assert!(log.contains("go: guest.wasm"), "{log}");
    assert_eq!(serve_body(&stage, "tz"), b"Europe/Istanbul");
}

#[tokio::test]
async fn a_go_guest_keeps_heap_across_idle_sleep() {
    let root = tmp("idle-heap");
    write(
        &root,
        &[
            ("go.mod", "module example.com/idleheap\n\ngo 1.24\n"),
            (
                "main.go",
                r#"package main

import (
	"fmt"
	"net/http"
)

var n int

func main() {
	http.HandleFunc("/", func(w http.ResponseWriter, r *http.Request) {
		n++
		fmt.Fprintf(w, "%d", n)
	})
	http.ListenAndServe(":8080", nil)
}
"#,
            ),
        ],
    );
    let (stage, log) = build_go("idle-heap", &root, None).await;
    assert!(log.contains("go: guest.wasm"), "{log}");
    let stage = stage.clone();
    let (first, second, cold) = std::thread::spawn(move || {
        let run = tmp("idle-heap-run");
        let rt = lacho_runtime::Runtime::new(lacho_runtime::RuntimeConfig {
            data_root: run.join("data"),
            max_instances: 2,
            warm_max: 2,
            host_memory_bytes: None,
            defaults: lacho_runtime::EffectiveLimits::builtin_defaults(),
            egress: lacho_runtime::EgressConfig::default(),
            addon_wasm: HashMap::new(),
            module_cache: None,
        })
        .unwrap();
        rt.bind_app("idle-heap", "org").unwrap();
        rt.deploy(
            "idle-heap",
            "d1",
            &stage,
            &lacho_runtime::DeployOptions::default(),
        )
        .unwrap();
        let hit = || {
            rt.serve(
                "idle-heap",
                lacho_runtime::Request {
                    method: "GET".into(),
                    path: "/".into(),
                    query: String::new(),
                    headers: vec![("host".into(), "idle-heap.test".into())],
                    body: vec![],
                },
            )
            .unwrap()
        };
        let first = hit();
        rt.sleep("idle-heap");
        let second = rt
            .serve(
                "idle-heap",
                lacho_runtime::Request {
                    method: "GET".into(),
                    path: "/".into(),
                    query: String::new(),
                    headers: vec![("host".into(), "idle-heap.test".into())],
                    body: vec![],
                },
            )
            .unwrap_or_else(|e| panic!("second hit: {e}"));
        rt.shutdown();
        (
            String::from_utf8(first.body).unwrap(),
            String::from_utf8(second.body).unwrap(),
            second.meta.cold,
        )
    })
    .join()
    .unwrap();
    assert_eq!(first, "1", "first hit");
    assert_eq!(second, "2", "idle restore must keep the counter");
    assert!(cold, "sleep must drop the warm slot");
}

/// One wasm, full idle cycle: a Go app with SQLite, Valkey and Postgres linked
/// into its module writes to all three, sleeps (memory image), wakes hot with
/// its data, keeps writing, then reloads (no image) and boots cold from files.
#[tokio::test]
async fn a_merged_go_app_sleeps_wakes_and_reloads_with_all_addons() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../test/fixtures/gin-app");
    let stage = tmp("gin-idle-stage");
    let env = HashMap::new();
    let cache = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("builder-gin");
    let out = SourceBuilder::new(cache.clone())
        .language(Arc::new(GoLanguage::new(cache, Some(GoConfig::default()))))
        .build(BuildRequest {
            org_id: "o",
            app_id: "gin-idle",
            deploy_id: "d",
            project_root: &fixture,
            stage: &stage,
            env: &env,
            server: None,
            ui: None,
            on_log: None,
        })
        .await
        .unwrap();
    let toolchain = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.toolchain");
    let mut addons = HashMap::new();
    for kind in ["sqlite", "valkey", "postgres"] {
        addons.insert(kind.to_string(), toolchain.join(format!("lacho-{kind}.wasm")));
    }
    let root = tmp("gin-idle-run");
    let opts = out.options.clone();
    std::thread::spawn(move || {
        let rt = lacho_runtime::Runtime::new(lacho_runtime::RuntimeConfig {
            data_root: root.join("data"),
            max_instances: 2,
            warm_max: 2,
            host_memory_bytes: None,
            defaults: lacho_runtime::EffectiveLimits::builtin_defaults(),
            egress: lacho_runtime::EgressConfig::default(),
            addon_wasm: addons,
            module_cache: Some(std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join("addon-modules")),
        })
        .unwrap();
        rt.bind_app("gin-idle", "org").unwrap();
        rt.set_policy(
            "gin-idle",
            &lacho_runtime::AppLimits {
                addons: Some(
                    ["sqlite", "valkey", "postgres"]
                        .into_iter()
                        .map(lacho_runtime::AddonSpec::new)
                        .collect(),
                ),
                ..Default::default()
            },
        )
        .unwrap();
        rt.deploy("gin-idle", "d1", &stage, &opts).unwrap();
        // One module for every thread: engines linked in, data written once.
        let deployed = std::fs::read(root.join("data/org/gin-idle/current/guest.wasm")).unwrap();
        for marker in ["__lacho_init_memory", "pg:pgl_initdb", "sqlite:lacho_addon_call", "valkey:lacho_addon_call"] {
            assert!(deployed.windows(marker.len()).any(|w| w == marker.as_bytes()), "{marker} missing from the deployed module");
        }
        let serve = |method: &str, path: &str, body: &str| {
            let reply = rt
                .serve(
                    "gin-idle",
                    lacho_runtime::Request {
                        method: method.into(),
                        path: path.into(),
                        query: String::new(),
                        headers: vec![("host".into(), "gin-idle.test".into())],
                        body: body.as_bytes().to_vec(),
                    },
                )
                .unwrap_or_else(|e| panic!("{method} {path}: {e}"));
            (
                reply.status,
                String::from_utf8_lossy(&reply.body).into_owned(),
                reply.meta.cold,
            )
        };
        let state = |serve: &dyn Fn(&str, &str, &str) -> (u16, String, bool)| {
            (
                serve("GET", "/api/notes", "").1,
                serve("GET", "/api/pg/notes", "").1,
                serve("GET", "/api/kv/color", "").1,
            )
        };

        // Hot: write to all three engines.
        let r = serve("POST", "/api/notes", "sql-one");
        assert_eq!(r.0, 200, "{}", r.1);
        assert_eq!(serve("POST", "/api/pg/notes", "pg-one").1, r#"{"id":1}"#);
        assert_eq!(serve("POST", "/api/kv/color", "blue").1, "1");
        let before = state(&serve);
        assert_eq!(before, (r#"["sql-one"]"#.into(), r#"["pg-one"]"#.into(), "blue".into()));

        // Idle: memory image of guest + engines. Wake restores it.
        rt.sleep("gin-idle");
        let (status, body, cold) = serve("GET", "/api/pg/notes", "");
        assert!(cold, "sleep must drop the warm slot");
        assert_eq!((status, body.as_str()), (200, r#"["pg-one"]"#), "postgres after wake");
        assert_eq!(state(&serve), before, "all engines after wake");

        // Keep writing after the wake.
        let r = serve("POST", "/api/notes", "sql-two");
        assert_eq!(r.0, 200, "{}", r.1);
        assert_eq!(serve("POST", "/api/pg/notes", "pg-two").1, r#"{"id":2}"#);
        assert_eq!(serve("POST", "/api/kv/color", "red").1, "2");

        // Sleep and wake twice more: images keep chaining.
        rt.sleep("gin-idle");
        assert_eq!(
            state(&serve),
            (r#"["sql-one","sql-two"]"#.into(), r#"["pg-one","pg-two"]"#.into(), "red".into()),
            "second wake"
        );

        // Reload: no image, cold boot from the engines' files.
        rt.reload("gin-idle");
        let (_, _, cold) = serve("GET", "/api/notes", "");
        assert!(cold, "reload boots fresh");
        assert_eq!(
            state(&serve),
            (r#"["sql-one","sql-two"]"#.into(), r#"["pg-one","pg-two"]"#.into(), "red".into()),
            "files after reload"
        );
        assert_eq!(serve("POST", "/api/pg/notes", "pg-three").1, r#"{"id":3}"#);
        rt.shutdown();
    })
    .join()
    .unwrap();
}

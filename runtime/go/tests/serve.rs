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
				ch := net.RegisterIo(id)
				rc = lachoIOPoll(id, &out[0], int32(len(out)), &n)
				if rc != 3 {
					break
				}
				<-ch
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

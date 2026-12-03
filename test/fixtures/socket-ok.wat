;; A normal program (`_start`) that answers every request with 200 `ok`
;; through Lacho's socket host, written by hand so the API and edge tests
;; need no compiler. Run as a command (any argument), it exits 0.
(module
  (import "wasi_snapshot_preview1" "args_sizes_get" (func $args_sizes_get (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "proc_exit" (func $proc_exit (param i32)))
  (import "lacho_host" "wait" (func $wait (result i32)))
  (import "lacho_host" "pause" (func $pause))
  (import "lacho_host" "try_accept" (func $try_accept (param i32 i32 i32 i32) (result i32)))
  (import "lacho_host" "respond" (func $respond (param i32 i32 i32) (result i32)))
  (memory (export "memory") 32)
  ;; As in a compiled program; an idle image saves the mutable globals.
  (global $sp (export "__stack_pointer") (mut i32) (i32.const 65536))

  ;; 16/20: out-params. 64: response. 65536: request, up to 2 MiB - 64 KiB.
  (data (i32.const 64) "HTTP/1.1 200 OK\0d\0acontent-type: text/plain\0d\0acontent-length: 2\0d\0a\0d\0aok")

  (func $accept_all
    (block $empty
      (loop $each
        (br_if $empty
          (i32.le_s
            (call $try_accept (i32.const 65536) (i32.const 2031616) (i32.const 16) (i32.const 20))
            (i32.const 0)))
        (drop (call $respond (i32.load (i32.const 16)) (i32.const 64) (i32.const 66)))
        (br $each))))

  (func $serve
    (local $rc i32)
    (loop $forever
      (local.set $rc (call $wait))
      (if (i32.eq (local.get $rc) (i32.const 1)) (then (return)))
      (if (i32.eq (local.get $rc) (i32.const 2)) (then (call $pause)))
      (call $accept_all)
      (br $forever)))

  (func (export "_start")
    (drop (call $args_sizes_get (i32.const 16) (i32.const 20)))
    (if (i32.gt_u (i32.load (i32.const 16)) (i32.const 1)) (then (call $proc_exit (i32.const 0))))
    (call $serve))

  (func (export "lacho_resume")
    (call $serve)))

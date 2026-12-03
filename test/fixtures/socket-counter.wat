;; A normal program (`_start`) that serves HTTP through Lacho's socket host,
;; written by hand so the runtime, edge and API tests need no compiler.
;;
;; Every request answers `count=N` (N = requests answered, mod 10). The last
;; byte of the request picks what else happens:
;;   `!`  traps (a crash)
;;   `~`  spins forever (a stuck app)
;;   `s`  waits on a 200ms host timer, then answers; other requests go on
;; Run as a command (any argument), it prints `count=N` and exits 0.
;;
;; The count lives in memory, so an idle image keeps it: asked for an image
;; (`wait` returns 2), the guest calls `pause`, and the host continues it in
;; `lacho_resume`.
(module
  (import "wasi_snapshot_preview1" "args_sizes_get" (func $args_sizes_get (param i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "fd_write" (func $fd_write (param i32 i32 i32 i32) (result i32)))
  (import "wasi_snapshot_preview1" "proc_exit" (func $proc_exit (param i32)))
  (import "lacho_host" "wait" (func $wait (result i32)))
  (import "lacho_host" "pause" (func $pause))
  (import "lacho_host" "try_accept" (func $try_accept (param i32 i32 i32 i32) (result i32)))
  (import "lacho_host" "respond" (func $respond (param i32 i32 i32) (result i32)))
  (import "lacho_host" "timer" (func $timer (param i64 i32) (result i32)))
  (import "lacho_host" "io_poll" (func $io_poll (param i32 i32 i32 i32) (result i32)))
  (memory (export "memory") 2)
  ;; As in a compiled program; an idle image saves the mutable globals.
  (global $sp (export "__stack_pointer") (mut i32) (i32.const 131072))

  ;; 0: count. 16/20: out-params. 32: iovec. 64: response (last byte = digit).
  ;; 1024: pending timers, 64 x (request id + 1, timer id). 65536: request.
  (data (i32.const 64) "HTTP/1.1 200 OK\0d\0acontent-type: text/plain\0d\0acontent-length: 7\0d\0a\0d\0acount=0")
  (global $resp i32 (i32.const 64))
  (global $resp_len i32 (i32.const 71))
  (global $pending i32 (i32.const 1024))
  (global $slots i32 (i32.const 64))
  (global $req i32 (i32.const 65536))
  (global $req_cap i32 (i32.const 65536))

  ;; Count one more and write the digit into the response.
  (func $bump
    (i32.store (i32.const 0) (i32.add (i32.load (i32.const 0)) (i32.const 1)))
    (i32.store8
      (i32.sub (i32.add (global.get $resp) (global.get $resp_len)) (i32.const 1))
      (i32.add (i32.const 48) (i32.rem_u (i32.load (i32.const 0)) (i32.const 10)))))

  (func $answer (param $id i32)
    (call $bump)
    (drop (call $respond (local.get $id) (global.get $resp) (global.get $resp_len))))

  ;; Answer the requests whose timer is done.
  (func $poll_timers
    (local $i i32) (local $at i32)
    (block $done
      (loop $each
        (br_if $done (i32.ge_u (local.get $i) (global.get $slots)))
        (local.set $at (i32.add (global.get $pending) (i32.shl (local.get $i) (i32.const 3))))
        (if (i32.ne (i32.load (local.get $at)) (i32.const 0))
          (then
            (if (i32.ne
                  (call $io_poll (i32.load offset=4 (local.get $at)) (i32.const 48) (i32.const 16) (i32.const 20))
                  (i32.const 3))
              (then
                (call $answer (i32.sub (i32.load (local.get $at)) (i32.const 1)))
                (i32.store (local.get $at) (i32.const 0))))))
        (local.set $i (i32.add (local.get $i) (i32.const 1)))
        (br $each))))

  ;; Remember request `id` until timer `t` is done.
  (func $hold (param $id i32) (param $t i32)
    (local $i i32) (local $at i32)
    (loop $each
      (local.set $at (i32.add (global.get $pending) (i32.shl (local.get $i) (i32.const 3))))
      (if (i32.eqz (i32.load (local.get $at)))
        (then
          (i32.store (local.get $at) (i32.add (local.get $id) (i32.const 1)))
          (i32.store offset=4 (local.get $at) (local.get $t))
          (return)))
      (local.set $i (i32.add (local.get $i) (i32.const 1)))
      (br_if $each (i32.lt_u (local.get $i) (global.get $slots))))
    unreachable)

  (func $accept_all
    (local $n i32) (local $id i32) (local $last i32)
    (block $empty
      (loop $each
        (local.set $n (call $try_accept (global.get $req) (global.get $req_cap) (i32.const 16) (i32.const 20)))
        (br_if $empty (i32.le_s (local.get $n) (i32.const 0)))
        (local.set $id (i32.load (i32.const 16)))
        (local.set $last (i32.load8_u (i32.sub (i32.add (global.get $req) (local.get $n)) (i32.const 1))))
        (if (i32.eq (local.get $last) (i32.const 33)) (then unreachable))
        (if (i32.eq (local.get $last) (i32.const 126)) (then (loop $spin (br $spin))))
        (if (i32.eq (local.get $last) (i32.const 115))
          (then
            (drop (call $timer (i64.const 200) (i32.const 20)))
            (call $hold (local.get $id) (i32.load (i32.const 20))))
          (else (call $answer (local.get $id))))
        (br $each))))

  (func $serve
    (local $rc i32)
    (loop $forever
      (local.set $rc (call $wait))
      (if (i32.eq (local.get $rc) (i32.const 1)) (then (return)))
      (if (i32.eq (local.get $rc) (i32.const 2)) (then (call $pause)))
      (call $poll_timers)
      (call $accept_all)
      (br $forever)))

  ;; A command: print `count=N` and exit.
  (func $command
    (i32.store (i32.const 32) (i32.sub (i32.add (global.get $resp) (global.get $resp_len)) (i32.const 7)))
    (i32.store (i32.const 36) (i32.const 7))
    (drop (call $fd_write (i32.const 1) (i32.const 32) (i32.const 1) (i32.const 24)))
    (call $proc_exit (i32.const 0)))

  (func (export "_start")
    (drop (call $args_sizes_get (i32.const 16) (i32.const 20)))
    (if (i32.gt_u (i32.load (i32.const 16)) (i32.const 1)) (then (call $command)))
    (call $serve))

  (func (export "lacho_resume")
    (call $serve)))

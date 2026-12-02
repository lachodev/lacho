//go:build wasip1

package net

import (
	"context"
	"io"
	"os"
	"runtime"
	"sync"
	"syscall"
	"time"
	_ "unsafe"
)

// Replaces the in-process network in GOROOT src/net/net_fake.go.
// Listen accepts the request the host already has. Dial sends the bytes
// the program wrote and reads the host's answer. The address is not a port.

const (
	kindListen = iota
	kindAccept
	kindDial
)

const (
	classPostgres int32 = 1
	classValkey   int32 = 2
	classHTTP     int32 = 3
)

//go:wasmimport lacho_host wait
func lachoWait() int32

//go:linkname lachoIdlePause runtime.lachoIdlePause
func lachoIdlePause()

// Nanoseconds until Go's next timer is due: 0 when one is due now, -1 when
// no timer is waiting.
//
//go:linkname lachoTimerWait runtime.lachoTimerWait
func lachoTimerWait() int64

// A host timer: the wait ends when it does.
//
//go:wasmimport lacho_host timer
func lachoTimer(ms int64, idOut *int32) int32

//go:wasmimport lacho_host job_drop
func lachoJobDrop(id int32)

//go:wasmimport lacho_host try_accept
func lachoTryAccept(ptr *byte, cap int32, idOut *int32, nOut *int32) int32

//go:wasmimport lacho_host respond
func lachoRespond(id int32, ptr *byte, n int32) int32

//go:wasmimport lacho_host dial
func lachoDial() int32

// The guest closed outbound connection id. A database that keeps a session
// per connection ends it.
//
//go:wasmimport lacho_host hangup
func lachoHangup(id int32)

//go:wasmimport lacho_host exchange
func lachoExchange(id int32, class int32, ptr *byte, n int32, out *byte, outCap int32, nOut *int32) int32

//go:wasmimport lacho_host valkey_wire
func lachoValkey(id int32, ptr *byte, n int32, out *byte, outCap int32, nOut *int32) int32

//go:wasmimport lacho_host postgres_wire
func lachoPostgres(id int32, ptr *byte, n int32, out *byte, outCap int32, nOut *int32) int32

// The program's own TLS: bytes pass through to the server its ClientHello
// names. 0 sent, -1 refused or failed.
//
//go:wasmimport lacho_host stream_write
func lachoStreamWrite(id int32, port int32, ptr *byte, n int32) int32

// n bytes read; -2 nothing yet; -3 the server closed; -1 failed.
//
//go:wasmimport lacho_host stream_read
func lachoStreamRead(id int32, out *byte, outCap int32) int32

// The poller is the only goroutine that blocks in the host. Every other
// goroutine parks on a channel, so a dial in one handler leaves the rest running.

var (
	ioMu       sync.Mutex
	dialWait   = map[int32]chan struct{}{}
	acceptWait chan struct{}
	pollOnce   sync.Once
)

//go:linkname rstAvoidanceDelay net/http.rstAvoidanceDelay
var rstAvoidanceDelay time.Duration

func init() {
	// net/http sleeps this long after every close so a TCP stack can
	// finish a FIN. There is no TCP stack here, and the sleep runs on
	// the only wasm thread, so the next request waits it out.
	rstAvoidanceDelay = 0
	pollOnce.Do(func() { go ioPoller() })
}

func ioPoller() {
	// The host timer that ends the wait when Go's next timer is due.
	var alarm int32
	for {
		// Go runs its timers (time.Sleep, tickers, deadlines) when it
		// schedules goroutines, and it schedules none while this goroutine
		// is inside the host. So the wait is told when the next timer is
		// due. After an idle sleep the host no longer knows the alarm; it
		// is set again here from Go's timers, on a clock that stood still
		// while the app slept.
		if alarm != 0 {
			lachoJobDrop(alarm)
			alarm = 0
		}
		if wait := lachoTimerWait(); wait == 0 {
			// A timer is due: let the scheduler run it.
			wakeWaiters()
			runtime.Gosched()
			continue
		} else if wait > 0 {
			var id int32
			if lachoTimer((wait+999_999)/1_000_000, &id) >= 0 {
				alarm = id
			}
		}
		switch lachoWait() {
		case 1:
			wakeWaiters()
			return
		case 2:
			lachoIdlePause()
			continue
		}
		for range 128 {
			wakeWaiters()
			runtime.Gosched()
		}
	}
}

func wakeWaiters() {
	ioMu.Lock()
	dials := dialWait
	dialWait = map[int32]chan struct{}{}
	acc := acceptWait
	acceptWait = nil
	ioMu.Unlock()
	for _, ch := range dials {
		select {
		case ch <- struct{}{}:
		default:
		}
	}
	if acc != nil {
		select {
		case acc <- struct{}{}:
		default:
		}
	}
}

func registerDial(id int32) chan struct{} {
	ch := make(chan struct{}, 1)
	ioMu.Lock()
	dialWait[id] = ch
	ioMu.Unlock()
	return ch
}

// RegisterIo parks the caller until a sqlite or file job finishes.
// The poller is the only goroutine inside the host wait.
func RegisterIo(id int32) chan struct{} {
	return lachoRegister(id)
}

//go:linkname lachoRegister
func lachoRegister(id int32) chan struct{} {
	return registerDial(id)
}

type fakeNetFD struct {
	fd           *netFD
	kind         int
	id           int32
	incoming     []byte
	readAt       int
	outgoing     []byte
	sent         bool
	started      bool
	hungUp       bool // the host was told this dialed connection is closed
	stream       bool // a TLS connection: bytes go through as they are
	port         int  // the port the program dialed
	flushed      int
	round        int
	mu           sync.Mutex
	readWait     chan struct{}
	readDeadline time.Time
}

func socket(_ context.Context, network string, family, sotype, _ int, _ bool, laddr, raddr sockaddr, ctrl func(context.Context, string, string, syscall.RawConn) error) (*netFD, error) {
	if sotype != syscall.SOCK_STREAM {
		return nil, os.NewSyscallError("socket", syscall.ENOTSUP)
	}
	if raddr != nil && ctrl != nil {
		return nil, os.NewSyscallError("socket", syscall.ENOTSUP)
	}
	fd := &netFD{family: family, sotype: sotype, net: network}
	if raddr == nil {
		if laddr != nil {
			fd.laddr = laddr
		}
		fd.fakeNetFD = &fakeNetFD{fd: fd, kind: kindListen}
		return fd, nil
	}
	id := lachoDial()
	if id < 0 {
		return nil, os.NewSyscallError("connect", syscall.ECONNREFUSED)
	}
	fd.isConnected = true
	// Dial checks these with a type assert. A nil or non-TCP address panics
	// the guest inside selfConnect before the first byte is written.
	local := &TCPAddr{IP: IPv4(127, 0, 0, 1), Port: 1}
	if ta, ok := laddr.(*TCPAddr); ok && ta != nil && ta.IP != nil {
		local = &TCPAddr{IP: append(IP(nil), ta.IP...), Port: ta.Port}
		if local.Port == 0 {
			local.Port = 1
		}
	}
	remote := &TCPAddr{IP: IPv4(127, 0, 0, 1), Port: 80}
	if ta, ok := raddr.(*TCPAddr); ok && ta != nil && ta.IP != nil {
		remote = &TCPAddr{IP: append(IP(nil), ta.IP...), Port: ta.Port}
		if remote.Port == 0 {
			remote.Port = 80
		}
	}
	if remote.Port == local.Port && remote.IP.Equal(local.IP) {
		local.Port = 1
		if remote.Port == 1 {
			local.Port = 2
		}
	}
	fd.laddr = local
	fd.raddr = remote
	fd.fakeNetFD = &fakeNetFD{fd: fd, kind: kindDial, id: id, port: remote.Port}
	return fd, nil
}

func sysSocket(_, _, _ int) (int, error) {
	return 0, os.NewSyscallError("socket", syscall.ENOSYS)
}

func (ffd *fakeNetFD) accept(laddr Addr) (*netFD, error) {
	if ffd.kind != kindListen {
		return nil, os.NewSyscallError("accept", syscall.EINVAL)
	}
	runtime.Gosched()
	id, buf, err := takeRequest()
	if err != nil {
		return nil, err
	}
	nfd := &netFD{
		family:      ffd.fd.family,
		sotype:      syscall.SOCK_STREAM,
		net:         "tcp",
		laddr:       laddr,
		raddr:       &TCPAddr{IP: IPv4(127, 0, 0, 1), Port: 1},
		isConnected: true,
	}
	nfd.fakeNetFD = &fakeNetFD{fd: nfd, kind: kindAccept, id: id, incoming: buf}
	return nfd, nil
}

func takeRequest() (int32, []byte, error) {
	for {
		if id, buf, err, ready := pollAccept(); ready {
			return id, buf, err
		}
		// Let the poller block in the host. A channel receive sleeps in
		// poll_oneoff, and a queued request does not wake that sleep.
		runtime.Gosched()
	}
}

func pollAccept() (int32, []byte, error, bool) {
	size := 64 * 1024
	for {
		buf := make([]byte, size)
		var id, need int32
		rc := lachoTryAccept(&buf[0], int32(len(buf)), &id, &need)
		switch {
		case rc > 0:
			return id, buf[:rc], nil, true
		case rc == 0:
			return 0, nil, nil, false
		case rc == -2:
			if need <= 0 || need > 16*1024*1024 {
				return 0, nil, os.NewSyscallError("accept", syscall.ENOBUFS), true
			}
			size = int(need)
		case rc == -1:
			return 0, nil, ErrClosed, true
		default:
			return 0, nil, os.NewSyscallError("accept", syscall.ECONNABORTED), true
		}
	}
}

func (ffd *fakeNetFD) Read(p []byte) (int, error) {
	if ffd.kind == kindDial {
		if err := ffd.exchange(); err != nil {
			return 0, err
		}
		if ffd.stream && ffd.readAt >= len(ffd.incoming) {
			if err := ffd.streamRecv(); err != nil {
				return 0, err
			}
		}
	}
	if ffd.readAt < len(ffd.incoming) {
		n := copy(p, ffd.incoming[ffd.readAt:])
		ffd.readAt += n
		return n, nil
	}
	// The request bytes are gone, and the client is still waiting for the
	// response. EOF here is what net/http treats as "client gone", and it
	// cancels the request while the handler is still running.
	if ffd.kind == kindAccept && !ffd.sent {
		return 0, ffd.waitForDeadline()
	}
	return 0, io.EOF
}

func (ffd *fakeNetFD) waitForDeadline() error {
	for {
		if ffd.readTimedOut() {
			return os.ErrDeadlineExceeded
		}
		ffd.mu.Lock()
		if ffd.readWait == nil {
			ffd.readWait = make(chan struct{})
		}
		ch := ffd.readWait
		ffd.mu.Unlock()
		if ffd.readTimedOut() {
			return os.ErrDeadlineExceeded
		}
		<-ch
	}
}

func (ffd *fakeNetFD) readTimedOut() bool {
	ffd.mu.Lock()
	defer ffd.mu.Unlock()
	t := ffd.readDeadline
	return !t.IsZero() && !time.Now().Before(t)
}

func (ffd *fakeNetFD) wakeRead() {
	ffd.mu.Lock()
	defer ffd.mu.Unlock()
	if ffd.readWait != nil {
		close(ffd.readWait)
		ffd.readWait = nil
	}
}

func (ffd *fakeNetFD) Write(p []byte) (int, error) {
	if ffd.kind == kindListen {
		return 0, os.NewSyscallError("write", syscall.EINVAL)
	}
	ffd.outgoing = append(ffd.outgoing, p...)
	if ffd.kind == kindAccept {
		ffd.finish()
	} else if err := ffd.exchange(); err != nil {
		return 0, err
	}
	return len(p), nil
}

func (ffd *fakeNetFD) Close() error {
	if ffd.kind == kindAccept {
		ffd.finish()
	} else if ffd.kind == kindDial {
		_ = ffd.exchange()
		if !ffd.hungUp {
			ffd.hungUp = true
			lachoHangup(ffd.id)
		}
	}
	return nil
}

func (ffd *fakeNetFD) closeRead() error  { return nil }
func (ffd *fakeNetFD) closeWrite() error { return ffd.Close() }

func (ffd *fakeNetFD) SetDeadline(t time.Time) error { return ffd.SetReadDeadline(t) }

func (ffd *fakeNetFD) SetReadDeadline(t time.Time) error {
	ffd.mu.Lock()
	ffd.readDeadline = t
	ffd.mu.Unlock()
	ffd.wakeRead()
	return nil
}

func (ffd *fakeNetFD) SetWriteDeadline(time.Time) error { return nil }

func (ffd *fakeNetFD) setReadBuffer(int) error  { return nil }
func (ffd *fakeNetFD) setWriteBuffer(int) error { return nil }
func (ffd *fakeNetFD) setLinger(int) error      { return nil }

func (ffd *fakeNetFD) dup() (*os.File, error) {
	return nil, os.NewSyscallError("dup", syscall.ENOTSUP)
}

func (ffd *fakeNetFD) readFrom(p []byte) (int, syscall.Sockaddr, error) {
	n, err := ffd.Read(p)
	return n, nil, err
}

func (ffd *fakeNetFD) readFromInet4(p []byte, _ *syscall.SockaddrInet4) (int, error) {
	return ffd.Read(p)
}

func (ffd *fakeNetFD) readFromInet6(p []byte, _ *syscall.SockaddrInet6) (int, error) {
	return ffd.Read(p)
}

func (ffd *fakeNetFD) readMsg(p, _ []byte, _ int) (int, int, int, syscall.Sockaddr, error) {
	n, err := ffd.Read(p)
	return n, 0, 0, nil, err
}

func (ffd *fakeNetFD) readMsgInet4(p, _ []byte, _ int, sa *syscall.SockaddrInet4) (int, int, int, error) {
	n, err := ffd.readFromInet4(p, sa)
	return n, 0, 0, err
}

func (ffd *fakeNetFD) readMsgInet6(p, _ []byte, _ int, sa *syscall.SockaddrInet6) (int, int, int, error) {
	n, err := ffd.readFromInet6(p, sa)
	return n, 0, 0, err
}

func (ffd *fakeNetFD) writeTo(p []byte, _ syscall.Sockaddr) (int, error) {
	return ffd.Write(p)
}

func (ffd *fakeNetFD) writeToInet4(p []byte, sa *syscall.SockaddrInet4) (int, error) {
	return ffd.writeTo(p, sa)
}

func (ffd *fakeNetFD) writeToInet6(p []byte, sa *syscall.SockaddrInet6) (int, error) {
	return ffd.writeTo(p, sa)
}

func (ffd *fakeNetFD) writeMsg(p, _ []byte, sa syscall.Sockaddr) (int, int, error) {
	n, err := ffd.writeTo(p, sa)
	return n, 0, err
}

func (ffd *fakeNetFD) writeMsgInet4(p, oob []byte, sa *syscall.SockaddrInet4) (int, int, error) {
	return ffd.writeMsg(p, oob, sa)
}

func (ffd *fakeNetFD) writeMsgInet6(p, oob []byte, sa *syscall.SockaddrInet6) (int, int, error) {
	return ffd.writeMsg(p, oob, sa)
}

func (ffd *fakeNetFD) finish() {
	if ffd.kind != kindAccept || ffd.sent || !httpMessageComplete(ffd.outgoing) {
		return
	}
	ffd.sent = true
	if len(ffd.outgoing) == 0 {
		return
	}
	lachoRespond(ffd.id, &ffd.outgoing[0], int32(len(ffd.outgoing)))
}

func (ffd *fakeNetFD) exchange() error {
	if ffd.kind != kindDial {
		return nil
	}
	if ffd.isStream() {
		return ffd.streamSend()
	}
	payload := ffd.pending()
	if len(payload) == 0 {
		return nil
	}
	class, ready := classify(payload)
	if !ready {
		ffd.round = 0
		return nil
	}
	if class == 0 {
		ffd.round = 0
		return os.NewSyscallError("write", syscall.EPROTONOSUPPORT)
	}
	size := 64 * 1024
	for {
		out := make([]byte, size)
		var n int32
		var rc int32
		switch class {
		case classValkey:
			rc = lachoValkey(ffd.id, &payload[0], int32(len(payload)), &out[0], int32(len(out)), &n)
		case classPostgres:
			rc = lachoPostgres(ffd.id, &payload[0], int32(len(payload)), &out[0], int32(len(out)), &n)
		default:
			rc = lachoExchange(ffd.id, class, &payload[0], int32(len(payload)), &out[0], int32(len(out)), &n)
		}
		if rc == 3 {
			for rc == 3 {
				runtime.Gosched()
				switch class {
				case classValkey:
					rc = lachoValkey(ffd.id, &payload[0], int32(len(payload)), &out[0], int32(len(out)), &n)
				case classPostgres:
					rc = lachoPostgres(ffd.id, &payload[0], int32(len(payload)), &out[0], int32(len(out)), &n)
				default:
					rc = lachoExchange(ffd.id, class, &payload[0], int32(len(payload)), &out[0], int32(len(out)), &n)
				}
			}
		}
		if rc == 2 {
			if n <= 0 || n > 16*1024*1024 {
				return os.NewSyscallError("read", syscall.ENOBUFS)
			}
			size = int(n)
			continue
		}
		if rc != 0 {
			return os.NewSyscallError("read", syscall.ECONNRESET)
		}
		got := append([]byte(nil), out[:n]...)
		if ffd.readAt >= len(ffd.incoming) {
			ffd.incoming = got
			ffd.readAt = 0
		} else {
			ffd.incoming = append(ffd.incoming, got...)
		}
		ffd.flushed += len(payload)
		ffd.round = 0
		ffd.started = true
		return nil
	}
}

// isStream reports a TLS connection: its first bytes are a handshake record.
func (ffd *fakeNetFD) isStream() bool {
	return ffd.stream || (!ffd.started && ffd.flushed == 0 && ffd.round == 0 &&
		len(ffd.outgoing) > 0 && ffd.outgoing[0] == 0x16)
}

// streamSend hands what the program wrote to the host. The ClientHello goes
// once it is whole: the host reads the server's name from it.
func (ffd *fakeNetFD) streamSend() error {
	if !ffd.stream {
		if !tlsRecordComplete(ffd.outgoing) {
			return nil
		}
		ffd.stream = true
		ffd.started = true
	}
	if len(ffd.outgoing) == 0 {
		return nil
	}
	if lachoStreamWrite(ffd.id, int32(ffd.port), &ffd.outgoing[0], int32(len(ffd.outgoing))) != 0 {
		return os.NewSyscallError("write", syscall.ECONNREFUSED)
	}
	ffd.outgoing = ffd.outgoing[:0]
	return nil
}

// streamRecv waits for what the server sends. The wait is registered before
// asking, so a wake that comes in between is not lost.
func (ffd *fakeNetFD) streamRecv() error {
	buf := make([]byte, 64*1024)
	for {
		ch := registerDial(ffd.id)
		n := lachoStreamRead(ffd.id, &buf[0], int32(len(buf)))
		switch {
		case n >= 0:
			ffd.incoming = buf[:n]
			ffd.readAt = 0
			return nil
		case n == -3:
			return nil
		case n != -2:
			return os.NewSyscallError("read", syscall.ECONNRESET)
		}
		ffd.mu.Lock()
		deadline := ffd.readDeadline
		ffd.mu.Unlock()
		if deadline.IsZero() {
			<-ch
			continue
		}
		wait := time.Until(deadline)
		if wait <= 0 {
			return os.ErrDeadlineExceeded
		}
		timer := time.NewTimer(wait)
		select {
		case <-ch:
			timer.Stop()
		case <-timer.C:
			return os.ErrDeadlineExceeded
		}
	}
}

// tlsRecordComplete reports a whole TLS record at the start of b.
func tlsRecordComplete(b []byte) bool {
	return len(b) >= 5 && len(b) >= 5+int(b[3])<<8+int(b[4])
}

func (ffd *fakeNetFD) pending() []byte {
	if ffd.round > 0 {
		end := ffd.flushed + ffd.round
		if end > len(ffd.outgoing) {
			end = len(ffd.outgoing)
		}
		return ffd.outgoing[ffd.flushed:end]
	}
	if ffd.flushed >= len(ffd.outgoing) {
		return nil
	}
	rest := ffd.outgoing[ffd.flushed:]
	_, ready := classify(rest)
	if !ready {
		return nil
	}
	ffd.round = len(rest)
	return ffd.outgoing[ffd.flushed:]
}

// classify reports the host class and whether the bytes are a whole message.
// 0 means the bytes are not a connection this host answers.
func classify(b []byte) (int32, bool) {
	if len(b) == 0 {
		return 0, false
	}
	if b[0] == 0x16 || isHTTP(b) {
		return classHTTP, httpMessageComplete(b)
	}
	if httpPrefix(b) {
		return classHTTP, false
	}
	if b[0] == '*' {
		return classValkey, true
	}
	if b[0] == 0 {
		return classifyPostgres(b)
	}
	if class, ready, ok := classifyFrontend(b); ok {
		return class, ready
	}
	if b[0] >= 'A' && b[0] <= 'Z' || b[0] >= 'a' && b[0] <= 'z' {
		if bytesContains(b, '\n') || len(b) >= 8 {
			return classValkey, true
		}
		return classValkey, false
	}
	if len(b) < 8 {
		return 0, false
	}
	return 0, true
}

func classifyPostgres(b []byte) (int32, bool) {
	if len(b) < 8 {
		return classPostgres, false
	}
	n := int(be(b[:4]))
	if n < 8 || n > 16*1024*1024 {
		return 0, true
	}
	if len(b) < n {
		return classPostgres, false
	}
	proto := be(b[4:8])
	if proto == 80877103 || proto == 80877102 || proto == 196608 {
		return classPostgres, true
	}
	return 0, true
}

func classifyFrontend(b []byte) (int32, bool, bool) {
	const types = "BCcDEFHPdfpQSX"
	if !bytesContains([]byte(types), b[0]) {
		return 0, false, false
	}
	if len(b) < 5 {
		return classPostgres, false, true
	}
	if b[1] != 0 {
		return 0, false, false
	}
	n := int(be(b[1:5]))
	if n < 4 || n > 16*1024*1024 {
		return 0, false, false
	}
	if len(b) < 1+n {
		return classPostgres, false, true
	}
	return classPostgres, true, true
}

func isHTTP(b []byte) bool {
	for _, m := range httpMethods {
		if hasPrefix(b, m) {
			return true
		}
	}
	return false
}

func httpPrefix(b []byte) bool {
	for _, m := range httpMethods {
		if hasPrefix(m, b) {
			return true
		}
	}
	return false
}

var httpMethods = [][]byte{
	[]byte("GET "), []byte("POST "), []byte("PUT "), []byte("HEAD "),
	[]byte("DELETE "), []byte("OPTIONS "), []byte("PATCH "), []byte("CONNECT "), []byte("TRACE "),
}

func httpMessageComplete(b []byte) bool {
	end := -1
	for i := 0; i+3 < len(b); i++ {
		if b[i] == '\r' && b[i+1] == '\n' && b[i+2] == '\r' && b[i+3] == '\n' {
			end = i
			break
		}
	}
	if end < 0 {
		return false
	}
	head, body := b[:end], b[end+4:]
	length := -1
	chunked := false
	for _, line := range splitLines(head) {
		lower := asciiLower(line)
		if rest, ok := cutPrefix(lower, []byte("content-length:")); ok {
			length = atoi(trimASCII(rest))
		} else if rest, ok := cutPrefix(lower, []byte("transfer-encoding:")); ok {
			chunked = bytesContains(rest, 'c') && hasChunked(rest)
		}
	}
	if chunked {
		for i := 0; i+4 < len(body); i++ {
			if body[i] == '0' && body[i+1] == '\r' && body[i+2] == '\n' && body[i+3] == '\r' && body[i+4] == '\n' {
				return true
			}
		}
		return false
	}
	if length >= 0 {
		return len(body) >= length
	}
	return true
}

func hasChunked(b []byte) bool {
	const word = "chunked"
	for i := 0; i+len(word) <= len(b); i++ {
		if string(b[i:i+len(word)]) == word {
			return true
		}
	}
	return false
}

func be(b []byte) uint32 {
	return uint32(b[0])<<24 | uint32(b[1])<<16 | uint32(b[2])<<8 | uint32(b[3])
}

func hasPrefix(b, prefix []byte) bool {
	if len(b) < len(prefix) {
		return false
	}
	for i := range prefix {
		if b[i] != prefix[i] {
			return false
		}
	}
	return true
}

func bytesContains(b []byte, c byte) bool {
	for _, x := range b {
		if x == c {
			return true
		}
	}
	return false
}

func splitLines(b []byte) [][]byte {
	var out [][]byte
	for len(b) > 0 {
		i := 0
		for i < len(b) && b[i] != '\n' {
			i++
		}
		line := b[:i]
		if len(line) > 0 && line[len(line)-1] == '\r' {
			line = line[:len(line)-1]
		}
		out = append(out, line)
		if i < len(b) {
			b = b[i+1:]
		} else {
			break
		}
	}
	return out
}

func asciiLower(b []byte) []byte {
	out := make([]byte, len(b))
	for i, c := range b {
		if c >= 'A' && c <= 'Z' {
			c += 'a' - 'A'
		}
		out[i] = c
	}
	return out
}

func cutPrefix(b, prefix []byte) ([]byte, bool) {
	if !hasPrefix(b, prefix) {
		return nil, false
	}
	return b[len(prefix):], true
}

func trimASCII(b []byte) []byte {
	for len(b) > 0 && (b[0] == ' ' || b[0] == '\t') {
		b = b[1:]
	}
	return b
}

func atoi(b []byte) int {
	if len(b) == 0 {
		return -1
	}
	n := 0
	for _, c := range b {
		if c < '0' || c > '9' {
			return -1
		}
		n = n*10 + int(c-'0')
	}
	return n
}

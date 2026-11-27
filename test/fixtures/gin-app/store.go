package main

import (
	"encoding/binary"
	"fmt"
	"io"
	"net"
	"strconv"
	"strings"
)

// Each write of a complete message is one host reply. The connection stays open.

func dial(payload []byte) ([]byte, error) {
	// The runtime routes by protocol bytes; this is the documented address.
	conn, err := net.Dial("tcp", "127.0.0.1:5432")
	if err != nil {
		return nil, err
	}
	defer conn.Close()
	if _, err := conn.Write(payload); err != nil {
		return nil, err
	}
	return io.ReadAll(conn)
}

func pgExec(sql string) error {
	raw, err := dial(simpleQuery(sql))
	if err != nil {
		return err
	}
	_, _, err = pgRows(raw)
	return err
}

func pgQuery(sql string, params ...string) ([][]string, error) {
	var raw []byte
	var err error
	if len(params) == 0 {
		raw, err = dial(simpleQuery(sql))
	} else {
		raw, err = dial(extendedQuery(sql, params))
	}
	if err != nil {
		return nil, err
	}
	rows, _, err := pgRows(raw)
	return rows, err
}

func simpleQuery(sql string) []byte {
	sql = strings.TrimSpace(sql)
	if !strings.HasSuffix(sql, ";") {
		sql += ";"
	}
	body := append([]byte(sql), 0)
	return message('Q', body)
}

func extendedQuery(sql string, params []string) []byte {
	parse := []byte{0}
	parse = append(parse, sql...)
	parse = append(parse, 0)
	parse = append(parse, 0, 0)

	bind := []byte{0, 0, 0, 0}
	bind = append(bind, byte(len(params)>>8), byte(len(params)))
	for _, p := range params {
		n := len(p)
		bind = append(bind, byte(n>>24), byte(n>>16), byte(n>>8), byte(n))
		bind = append(bind, p...)
	}
	bind = append(bind, 0, 0)

	var out []byte
	out = append(out, message('P', parse)...)
	out = append(out, message('B', bind)...)
	out = append(out, message('D', []byte{'P', 0})...)
	out = append(out, message('E', []byte{0, 0, 0, 0, 0})...)
	out = append(out, message('S', nil)...)
	return out
}

func message(tag byte, body []byte) []byte {
	n := uint32(len(body) + 4)
	out := []byte{tag, byte(n >> 24), byte(n >> 16), byte(n >> 8), byte(n)}
	return append(out, body...)
}

func pgRows(raw []byte) ([][]string, string, error) {
	var rows [][]string
	var command string
	var errMsg string
	for i := 0; i+5 <= len(raw); {
		tag := raw[i]
		n := int(binary.BigEndian.Uint32(raw[i+1 : i+5]))
		if n < 4 || i+1+n > len(raw) {
			return nil, "", fmt.Errorf("truncated postgres reply")
		}
		body := raw[i+5 : i+1+n]
		switch tag {
		case 'D':
			row, err := dataRow(body)
			if err != nil {
				return nil, "", err
			}
			rows = append(rows, row)
		case 'C':
			command = cstr(body)
		case 'E':
			errMsg = pgError(body)
		}
		i += 1 + n
	}
	if errMsg != "" {
		return nil, command, fmt.Errorf("%s", errMsg)
	}
	return rows, command, nil
}

func dataRow(body []byte) ([]string, error) {
	if len(body) < 2 {
		return nil, fmt.Errorf("short data row")
	}
	n := int(binary.BigEndian.Uint16(body[:2]))
	i := 2
	row := make([]string, 0, n)
	for range n {
		if i+4 > len(body) {
			return nil, fmt.Errorf("short data row")
		}
		size := int(int32(binary.BigEndian.Uint32(body[i : i+4])))
		i += 4
		if size < 0 {
			row = append(row, "")
			continue
		}
		if i+size > len(body) {
			return nil, fmt.Errorf("short data row")
		}
		row = append(row, string(body[i:i+size]))
		i += size
	}
	return row, nil
}

func pgError(body []byte) string {
	for i := 0; i < len(body) && body[i] != 0; {
		code := body[i]
		i++
		end := strings.IndexByte(string(body[i:]), 0)
		if end < 0 {
			break
		}
		if code == 'M' {
			return string(body[i : i+end])
		}
		i += end + 1
	}
	return "postgres error"
}

func cstr(b []byte) string {
	if i := strings.IndexByte(string(b), 0); i >= 0 {
		return string(b[:i])
	}
	return string(b)
}

func redis(args ...string) (string, error) {
	var b strings.Builder
	fmt.Fprintf(&b, "*%d\r\n", len(args))
	for _, a := range args {
		fmt.Fprintf(&b, "$%d\r\n%s\r\n", len(a), a)
	}
	raw, err := dial([]byte(b.String()))
	if err != nil {
		return "", err
	}
	return resp(raw)
}

func resp(raw []byte) (string, error) {
	if len(raw) == 0 {
		return "", fmt.Errorf("empty valkey reply")
	}
	line, rest, ok := cutLine(raw)
	if !ok {
		return "", fmt.Errorf("truncated valkey reply")
	}
	switch raw[0] {
	case '+', ':':
		return line, nil
	case '-':
		return "", fmt.Errorf("%s", line)
	case '$':
		n, err := strconv.Atoi(line)
		if err != nil {
			return "", err
		}
		if n < 0 {
			return "", nil
		}
		if len(rest) < n {
			return "", fmt.Errorf("truncated valkey bulk")
		}
		return string(rest[:n]), nil
	default:
		return "", fmt.Errorf("unexpected valkey reply %q", raw)
	}
}

func cutLine(b []byte) (string, []byte, bool) {
	i := strings.Index(string(b), "\r\n")
	if i < 0 {
		return "", nil, false
	}
	return string(b[1:i]), b[i+2:], true
}

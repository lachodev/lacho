package main

import (
	"encoding/binary"
	"fmt"
	"net"
)

//go:wasmimport lacho_host sqlite_exec
func lachoSQLite(sql *byte, sqlLen int32, params *byte, paramsLen int32, out *byte, outCap int32, nOut *int32) int32

//go:wasmimport lacho_host io_poll
func lachoIOPoll(id int32, out *byte, outCap int32, nOut *int32) int32

func sqliteExec(sql string) error {
	_, err := sqliteCall(sql, nil)
	return err
}

func sqliteInsert(sql, value string) (int64, error) {
	frame, err := sqliteCall(sql, textParam(value))
	if err != nil {
		return 0, err
	}
	if len(frame) < 17 {
		return 0, fmt.Errorf("short sqlite reply")
	}
	return int64(binary.LittleEndian.Uint64(frame[9:17])), nil
}

func sqliteQuery(sql string) ([]string, error) {
	frame, err := sqliteCall(sql, nil)
	if err != nil {
		return nil, err
	}
	return sqliteBodies(frame)
}

func sqliteCall(sql string, params []byte) ([]byte, error) {
	query := []byte(sql)
	scratch := byte(0)
	paramPtr := &scratch
	paramLen := int32(0)
	if len(params) > 0 {
		paramPtr = &params[0]
		paramLen = int32(len(params))
	}
	size := 4096
	for {
		out := make([]byte, size)
		var n int32
		rc := lachoSQLite(&query[0], int32(len(query)), paramPtr, paramLen, &out[0], int32(len(out)), &n)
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
		if rc == 2 {
			if n <= 0 || n > 16*1024*1024 {
				return nil, fmt.Errorf("sqlite reply too large")
			}
			size = int(n)
			continue
		}
		if rc != 0 {
			return nil, fmt.Errorf("sqlite call failed")
		}
		out = out[:n]
		if len(out) == 0 {
			return nil, fmt.Errorf("empty sqlite reply")
		}
		if out[0] == 1 {
			msg := "sqlite error"
			if len(out) >= 5 {
				ln := int(binary.LittleEndian.Uint32(out[1:5]))
				if 5+ln <= len(out) {
					msg = string(out[5 : 5+ln])
				}
			}
			return nil, fmt.Errorf("%s", msg)
		}
		return out, nil
	}
}

func textParam(value string) []byte {
	b := make([]byte, 4+1+4+len(value))
	binary.LittleEndian.PutUint32(b[0:4], 1)
	b[4] = 3
	binary.LittleEndian.PutUint32(b[5:9], uint32(len(value)))
	copy(b[9:], value)
	return b
}

func sqliteBodies(frame []byte) ([]string, error) {
	if len(frame) < 17 {
		return nil, fmt.Errorf("short sqlite reply")
	}
	i := 17
	if i+4 > len(frame) {
		return nil, fmt.Errorf("short sqlite reply")
	}
	cols := int(binary.LittleEndian.Uint32(frame[i : i+4]))
	i += 4
	for range cols {
		if i+4 > len(frame) {
			return nil, fmt.Errorf("short sqlite column")
		}
		n := int(binary.LittleEndian.Uint32(frame[i : i+4]))
		i += 4 + n
	}
	if i+4 > len(frame) {
		return nil, fmt.Errorf("short sqlite rows")
	}
	nrows := int(binary.LittleEndian.Uint32(frame[i : i+4]))
	i += 4
	out := make([]string, 0, nrows)
	for range nrows {
		for c := range cols {
			if i >= len(frame) {
				return nil, fmt.Errorf("short sqlite cell")
			}
			kind := frame[i]
			i++
			var text string
			switch kind {
			case 0:
			case 1:
				if i+8 > len(frame) {
					return nil, fmt.Errorf("short sqlite int")
				}
				i += 8
			case 2:
				if i+8 > len(frame) {
					return nil, fmt.Errorf("short sqlite real")
				}
				i += 8
			case 3, 4:
				if i+4 > len(frame) {
					return nil, fmt.Errorf("short sqlite text")
				}
				n := int(binary.LittleEndian.Uint32(frame[i : i+4]))
				i += 4
				if i+n > len(frame) {
					return nil, fmt.Errorf("short sqlite text")
				}
				text = string(frame[i : i+n])
				i += n
			default:
				return nil, fmt.Errorf("unknown sqlite cell")
			}
			if c == 0 {
				out = append(out, text)
			}
		}
	}
	return out, nil
}

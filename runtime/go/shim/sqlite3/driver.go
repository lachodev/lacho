// Package sqlite3 is the host SQLite driver. It registers the name
// database/sql and Gorm already use. Queries run on the host addon.
package sqlite3

import (
	"context"
	"database/sql"
	"database/sql/driver"
	"encoding/binary"
	"fmt"
	"io"
	"math"
	"net"
	"time"
)

func init() {
	sql.Register("sqlite3", &SQLiteDriver{})
}

// SQLiteConn is the connection type mattn/go-sqlite3 exports. Callers run
// per-connection SQL (PRAGMA) through database/sql's ExecerContext, and
// set sqlite3_limit through SetLimit.
type SQLiteConn = conn

// SQLITE_LIMIT_LENGTH is sqlite3_limit's id for the largest string or blob.
const SQLITE_LIMIT_LENGTH = 0

func (c *conn) SetLimit(id int, newVal int) int {
	if id != SQLITE_LIMIT_LENGTH {
		return 0
	}
	old := c.lengthLimit
	if old == 0 {
		old = 1_000_000_000
	}
	c.lengthLimit = newVal
	return old
}

// SQLiteDriver is the driver type mattn/go-sqlite3 exports. ConnectHook
// runs once for every connection the pool opens.
type SQLiteDriver struct {
	ConnectHook func(*SQLiteConn) error
}

func (d *SQLiteDriver) Open(string) (driver.Conn, error) {
	c := &conn{}
	if d.ConnectHook != nil {
		if err := d.ConnectHook(c); err != nil {
			return nil, err
		}
	}
	return c, nil
}

type conn struct {
	lengthLimit int
}

func (c *conn) Prepare(query string) (driver.Stmt, error) {
	return &stmt{c: c, query: query}, nil
}

func (c *conn) Close() error { return nil }

func (c *conn) Begin() (driver.Tx, error) {
	if _, err := c.exec("BEGIN", nil); err != nil {
		return nil, err
	}
	return tx{c}, nil
}

func (c *conn) CheckNamedValue(nv *driver.NamedValue) error {
	switch v := nv.Value.(type) {
	case time.Time:
		nv.Value = v.UTC().Format(time.RFC3339Nano)
		return nil
	case bool:
		if v {
			nv.Value = int64(1)
		} else {
			nv.Value = int64(0)
		}
		return nil
	default:
		var err error
		nv.Value, err = driver.DefaultParameterConverter.ConvertValue(nv.Value)
		return err
	}
}

func (c *conn) ExecContext(_ context.Context, query string, args []driver.NamedValue) (driver.Result, error) {
	return c.exec(query, args)
}

func (c *conn) QueryContext(_ context.Context, query string, args []driver.NamedValue) (driver.Rows, error) {
	return c.query(query, args)
}

func (c *conn) exec(query string, args []driver.NamedValue) (driver.Result, error) {
	frame, err := call(query, args)
	if err != nil {
		return nil, err
	}
	return frame.result(), nil
}

func (c *conn) query(query string, args []driver.NamedValue) (driver.Rows, error) {
	frame, err := call(query, args)
	if err != nil {
		return nil, err
	}
	parseTimeCells(frame)
	return &rows{cols: frame.cols, data: frame.rows}, nil
}

func parseTimeCells(f *frame) {
	for _, row := range f.rows {
		for i, value := range row {
			text, ok := value.(string)
			if !ok {
				continue
			}
			if parsed, ok := parseSQLTime(text); ok {
				row[i] = parsed
			}
		}
	}
}

func parseSQLTime(text string) (time.Time, bool) {
	layouts := []string{
		time.RFC3339Nano,
		time.RFC3339,
		"2006-01-02 15:04:05.999999999-07:00",
		"2006-01-02 15:04:05.999999999Z07:00",
		"2006-01-02 15:04:05.999999999",
		"2006-01-02 15:04:05",
		"2006-01-02T15:04:05",
		"2006-01-02 15:04",
		"2006-01-02",
	}
	for _, layout := range layouts {
		if parsed, err := time.Parse(layout, text); err == nil {
			return parsed, true
		}
	}
	return time.Time{}, false
}

type tx struct{ c *conn }

func (t tx) Commit() error {
	_, err := t.c.exec("COMMIT", nil)
	return err
}

func (t tx) Rollback() error {
	_, err := t.c.exec("ROLLBACK", nil)
	return err
}

type stmt struct {
	c     *conn
	query string
}

func (s *stmt) Close() error { return nil }

func (s *stmt) NumInput() int { return -1 }

func (s *stmt) Exec(args []driver.Value) (driver.Result, error) {
	return s.c.exec(s.query, named(args))
}

func (s *stmt) Query(args []driver.Value) (driver.Rows, error) {
	return s.c.query(s.query, named(args))
}

type result struct {
	changes int64
	rowid   int64
}

func (r result) LastInsertId() (int64, error) { return r.rowid, nil }

func (r result) RowsAffected() (int64, error) { return r.changes, nil }

type rows struct {
	cols []string
	data [][]driver.Value
	i    int
}

func (r *rows) Columns() []string { return r.cols }

func (r *rows) Close() error { return nil }

func (r *rows) Next(dest []driver.Value) error {
	if r.i >= len(r.data) {
		return io.EOF
	}
	row := r.data[r.i]
	r.i++
	for i := range dest {
		if i < len(row) {
			dest[i] = row[i]
		} else {
			dest[i] = nil
		}
	}
	return nil
}

type frame struct {
	changes int64
	rowid   int64
	cols    []string
	rows    [][]driver.Value
}

func (f *frame) result() driver.Result {
	return result{changes: f.changes, rowid: f.rowid}
}

func named(args []driver.Value) []driver.NamedValue {
	out := make([]driver.NamedValue, len(args))
	for i, v := range args {
		out[i] = driver.NamedValue{Ordinal: i + 1, Value: v}
	}
	return out
}

func call(query string, args []driver.NamedValue) (*frame, error) {
	params, err := encode(args)
	if err != nil {
		return nil, err
	}
	raw, err := host(query, params)
	if err != nil {
		return nil, err
	}
	return decode(raw)
}

func encode(args []driver.NamedValue) ([]byte, error) {
	if len(args) == 0 {
		return nil, nil
	}
	out := make([]byte, 4)
	binary.LittleEndian.PutUint32(out, uint32(len(args)))
	for _, arg := range args {
		switch v := arg.Value.(type) {
		case nil:
			out = append(out, 0)
		case int64:
			out = append(out, 1)
			out = binary.LittleEndian.AppendUint64(out, uint64(v))
		case float64:
			out = append(out, 2)
			out = binary.LittleEndian.AppendUint64(out, math.Float64bits(v))
		case string:
			out = append(out, 3)
			out = appendU32(out, len(v))
			out = append(out, v...)
		case []byte:
			out = append(out, 4)
			out = appendU32(out, len(v))
			out = append(out, v...)
		default:
			return nil, fmt.Errorf("sqlite parameter %T", arg.Value)
		}
	}
	return out, nil
}

func appendU32(out []byte, n int) []byte {
	var buf [4]byte
	binary.LittleEndian.PutUint32(buf[:], uint32(n))
	return append(out, buf[:]...)
}

func decode(raw []byte) (*frame, error) {
	if len(raw) == 0 {
		return nil, fmt.Errorf("empty sqlite reply")
	}
	if raw[0] == 1 {
		msg := "sqlite error"
		if len(raw) >= 5 {
			n := int(binary.LittleEndian.Uint32(raw[1:5]))
			if 5+n <= len(raw) {
				msg = string(raw[5 : 5+n])
			}
		}
		return nil, fmt.Errorf("%s", msg)
	}
	if len(raw) < 17 {
		return nil, fmt.Errorf("short sqlite reply")
	}
	f := &frame{
		changes: int64(binary.LittleEndian.Uint64(raw[1:9])),
		rowid:   int64(binary.LittleEndian.Uint64(raw[9:17])),
	}
	i := 17
	if i+4 > len(raw) {
		return nil, fmt.Errorf("short sqlite reply")
	}
	ncols := int(binary.LittleEndian.Uint32(raw[i : i+4]))
	i += 4
	f.cols = make([]string, ncols)
	for c := 0; c < ncols; c++ {
		if i+4 > len(raw) {
			return nil, fmt.Errorf("short sqlite column")
		}
		n := int(binary.LittleEndian.Uint32(raw[i : i+4]))
		i += 4
		if i+n > len(raw) {
			return nil, fmt.Errorf("short sqlite column")
		}
		f.cols[c] = string(raw[i : i+n])
		i += n
	}
	if i+4 > len(raw) {
		return nil, fmt.Errorf("short sqlite rows")
	}
	nrows := int(binary.LittleEndian.Uint32(raw[i : i+4]))
	i += 4
	f.rows = make([][]driver.Value, nrows)
	for r := 0; r < nrows; r++ {
		row := make([]driver.Value, ncols)
		for c := 0; c < ncols; c++ {
			if i >= len(raw) {
				return nil, fmt.Errorf("short sqlite cell")
			}
			kind := raw[i]
			i++
			switch kind {
			case 0:
				row[c] = nil
			case 1:
				if i+8 > len(raw) {
					return nil, fmt.Errorf("short sqlite int")
				}
				row[c] = int64(binary.LittleEndian.Uint64(raw[i : i+8]))
				i += 8
			case 2:
				if i+8 > len(raw) {
					return nil, fmt.Errorf("short sqlite real")
				}
				row[c] = math.Float64frombits(binary.LittleEndian.Uint64(raw[i : i+8]))
				i += 8
			case 3, 4:
				if i+4 > len(raw) {
					return nil, fmt.Errorf("short sqlite text")
				}
				n := int(binary.LittleEndian.Uint32(raw[i : i+4]))
				i += 4
				if i+n > len(raw) {
					return nil, fmt.Errorf("short sqlite text")
				}
				b := append([]byte(nil), raw[i:i+n]...)
				i += n
				if kind == 3 {
					row[c] = string(b)
				} else {
					row[c] = b
				}
			default:
				return nil, fmt.Errorf("unknown sqlite cell")
			}
		}
		f.rows[r] = row
	}
	return f, nil
}

//go:wasmimport lacho_host sqlite_exec
func lachoSQLite(sql *byte, sqlLen int32, params *byte, paramsLen int32, out *byte, outCap int32, nOut *int32) int32

//go:wasmimport lacho_host io_poll
func lachoIOPoll(id int32, out *byte, outCap int32, nOut *int32) int32

func host(query string, params []byte) ([]byte, error) {
	sql := []byte(query)
	if len(sql) == 0 {
		return nil, fmt.Errorf("empty sql")
	}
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
		rc := lachoSQLite(&sql[0], int32(len(sql)), paramPtr, paramLen, &out[0], int32(len(out)), &n)
		if rc == 3 {
			id := n
			for {
				rc = lachoIOPoll(id, &out[0], int32(len(out)), &n)
				if rc != 3 {
					break
				}
				// In-process sqlite is usually already done. Park only if
				// the host still has the job on the delayed pool.
				<-net.RegisterIo(id)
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
		return out[:n], nil
	}
}

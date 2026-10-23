package main

import (
	"io"
	"net/http"
	"strconv"

	"github.com/gin-gonic/gin"
)

func main() {
	gin.SetMode(gin.ReleaseMode)
	r := gin.New()
	r.POST("/api/notes", addNote)
	r.GET("/api/notes", listNotes)
	r.POST("/api/pg/notes", addPgNote)
	r.GET("/api/pg/notes", listPgNotes)
	r.POST("/api/kv/:key", kvSet)
	r.GET("/api/kv/:key", kvGet)
	r.Run(":8080")
}

func addNote(c *gin.Context) {
	body, _ := io.ReadAll(c.Request.Body)
	if err := sqliteExec("CREATE TABLE IF NOT EXISTS notes (id INTEGER PRIMARY KEY, body TEXT NOT NULL)"); err != nil {
		c.String(http.StatusBadRequest, err.Error())
		return
	}
	rowid, err := sqliteInsert("INSERT INTO notes (body) VALUES (?)", string(body))
	if err != nil {
		c.String(http.StatusBadRequest, err.Error())
		return
	}
	c.JSON(http.StatusOK, gin.H{"id": rowid})
}

func listNotes(c *gin.Context) {
	rows, err := sqliteQuery("SELECT body FROM notes ORDER BY id")
	if err != nil {
		c.String(http.StatusBadRequest, err.Error())
		return
	}
	c.JSON(http.StatusOK, rows)
}

func addPgNote(c *gin.Context) {
	body, _ := io.ReadAll(c.Request.Body)
	if err := pgExec("CREATE TABLE IF NOT EXISTS notes (id SERIAL PRIMARY KEY, body TEXT NOT NULL)"); err != nil {
		c.String(http.StatusBadRequest, err.Error())
		return
	}
	rows, err := pgQuery("INSERT INTO notes (body) VALUES ($1) RETURNING id", string(body))
	if err != nil {
		c.String(http.StatusBadRequest, err.Error())
		return
	}
	id := 0
	if len(rows) > 0 && len(rows[0]) > 0 {
		id, _ = strconv.Atoi(rows[0][0])
	}
	c.JSON(http.StatusOK, gin.H{"id": id})
}

func listPgNotes(c *gin.Context) {
	rows, err := pgQuery("SELECT body FROM notes ORDER BY id")
	if err != nil {
		c.String(http.StatusBadRequest, err.Error())
		return
	}
	out := make([]string, 0, len(rows))
	for _, row := range rows {
		if len(row) > 0 {
			out = append(out, row[0])
		}
	}
	c.JSON(http.StatusOK, out)
}

func kvSet(c *gin.Context) {
	body, _ := io.ReadAll(c.Request.Body)
	if _, err := redis("SET", c.Param("key"), string(body)); err != nil {
		c.String(http.StatusBadRequest, err.Error())
		return
	}
	n, err := redis("INCR", "writes")
	if err != nil {
		c.String(http.StatusBadRequest, err.Error())
		return
	}
	c.String(http.StatusOK, n)
}

func kvGet(c *gin.Context) {
	v, err := redis("GET", c.Param("key"))
	if err != nil {
		c.String(http.StatusBadRequest, err.Error())
		return
	}
	if v == "" {
		c.Status(http.StatusNotFound)
		return
	}
	c.String(http.StatusOK, v)
}

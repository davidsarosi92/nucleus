// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package nucleus_test

import (
	"context"
	"database/sql"
	"fmt"
	"log"
	"strings"
	"time"

	"github.com/davidsarosi92/nucleus-go"
)

// The README's code, compiled (not run: it needs a server).

func Example() {
	ctx := context.Background()
	c, err := nucleus.Connect(ctx, "nucleus://nucleus:nucleus@127.0.0.1:20035/nucleus")
	if err != nil {
		log.Fatal(err)
	}
	defer c.Close()

	if _, err := c.Exec(ctx, "INSERT INTO t (id, name) VALUES ($1, $2)", 1, "Ann"); err != nil {
		log.Fatal(err)
	}
	rows, err := c.Query(ctx, "SELECT id, name FROM t WHERE id < $1", 100)
	if err != nil {
		log.Fatal(err)
	}
	defer rows.Close()
	for rows.Next() {
		var id int
		var name string
		if err := rows.Scan(&id, &name); err != nil {
			log.Fatal(err)
		}
		fmt.Println(id, name)
	}
	if err := rows.Err(); err != nil { // a result cut short is an error
		log.Fatal(err)
	}
}

func Example_databaseSQL() {
	db, err := sql.Open("nucleus", "nucleus://nucleus:nucleus@127.0.0.1:20035/nucleus")
	if err != nil {
		log.Fatal(err)
	}
	defer db.Close()
	var tags []string
	err = db.QueryRow("SELECT tags FROM t WHERE id = $1", 1).Scan(nucleus.ScanInto(&tags))
	if err != nil {
		log.Fatal(err)
	}
}

func ExampleConn_Exec_timeout() {
	c, err := nucleus.Connect(context.Background(), "")
	if err != nil {
		log.Fatal(err)
	}
	ctx, cancel := context.WithTimeout(context.Background(), 2*time.Second)
	defer cancel()
	_, err = c.Exec(ctx, "SELECT count(*) FROM big") // stopped after 2 s, on the server too
	fmt.Println(err)
}

func ExampleConn_Transaction() {
	ctx := context.Background()
	c, err := nucleus.Connect(ctx, "")
	if err != nil {
		log.Fatal(err)
	}
	err = c.Transaction(ctx, func() error {
		if _, err := c.Exec(ctx, "UPDATE accounts SET n = n - 1 WHERE id = $1", 1); err != nil {
			return err // rolled back
		}
		_, err := c.Exec(ctx, "UPDATE accounts SET n = n + 1 WHERE id = $1", 2)
		return err
	})
	if err != nil {
		log.Fatal(err)
	}
	replies, err := c.Pipeline(ctx, []nucleus.Statement{
		{SQL: "INSERT INTO t VALUES ($1, $2)", Params: []any{1, "a"}},
		{SQL: "SELECT count(*) FROM t"},
	})
	if err != nil {
		log.Fatal(err)
	}
	fmt.Println(replies[1].Result.Rows)
	_, err = c.ExecMany(ctx, "INSERT INTO t VALUES ($1, $2)", [][]any{{2, "b"}, {3, "c"}})
	if err != nil {
		log.Fatal(err)
	}
	_, err = c.CopyIn(ctx, "COPY t FROM STDIN (FORMAT csv)", strings.NewReader("4,d\n5,e\n"))
	if err != nil {
		log.Fatal(err)
	}
	_, err = c.Load(ctx, "t", []string{"id", "name"}, [][]any{{6, "f"}, {7, nil}})
	if err != nil {
		log.Fatal(err)
	}
}

func ExampleConn_Subscribe() {
	ctx := context.Background()
	c, err := nucleus.Connect(ctx, "")
	if err != nil {
		log.Fatal(err)
	}
	live, err := c.Subscribe(ctx, "SELECT id, title FROM todo WHERE NOT done ORDER BY id")
	if err != nil {
		log.Fatal(err)
	}
	for {
		changes, err := live.Changes(ctx, 30*time.Second)
		if err != nil {
			log.Fatal(err)
		}
		fmt.Println(len(changes), live.Rows())
	}
}

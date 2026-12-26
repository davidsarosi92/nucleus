// SPDX-FileCopyrightText: 2026 Dávid Sárosi
// SPDX-License-Identifier: MIT

package nucleus

import (
	"context"
	"database/sql"
	"os"
	"slices"
	"strconv"
	"strings"
	"testing"
	"time"
)

// kill ends a server that scripts/cluster-tests.sh started for this test.
func kill(t *testing.T, pid string) {
	t.Helper()
	n, err := strconv.Atoi(pid)
	check(t, err)
	p, err := os.FindProcess(n)
	check(t, err)
	check(t, p.Kill())
}

// A primary and two replicas (scripts/cluster-tests.sh): the target settled
// on whatever the order, one's writes read on a replica by the commit
// token, the new primary found after the primary is killed, and a
// transaction block the kill cut off not continued there.
func TestClusterFailover(t *testing.T) {
	cluster := env(t, "NUCLEUS_CLUSTER")
	servers := strings.Split(cluster, ",")
	back := slices.Clone(servers)
	slices.Reverse(back)
	url := "nucleus://nucleus:nucleus@" + strings.Join(back, ",") + "/nucleus"
	ctx, cancel := context.WithTimeout(context.Background(), 90*time.Second)
	defer cancel()
	connect := func(url string) *Conn {
		t.Helper()
		c, err := Connect(ctx, url)
		check(t, err)
		t.Cleanup(func() { c.Close() })
		return c
	}
	writer, txn, undo := connect(url), connect(url), connect(url)
	// The reader from the primary: passed by.
	reader := connect("nucleus://nucleus:nucleus@" + cluster + "/nucleus?target=replica")
	db, err := sql.Open("nucleus", url)
	check(t, err)
	defer db.Close()
	db.SetMaxOpenConns(1)
	same(t, []any{writer.Server(), writer.Role(), reader.Role()}, []any{servers[0], RolePrimary, RoleReplica})
	n := table()
	exec(t, writer, ctx, "CREATE TABLE "+n+" (id bigint PRIMARY KEY)")
	exec(t, writer, ctx, "INSERT INTO "+n+" VALUES (1)")
	token := writer.LastCommit()
	has, err := reader.WaitCommit(ctx, token, 5*time.Second)
	check(t, err)
	same(t, []any{has, one(t, reader, ctx, "SELECT count(*) FROM "+n)}, []any{true, "1"})
	had := reader.LastCommit()
	check(t, reader.Reconnect(ctx))
	same(t, reader.LastCommit(), had) // the token outlives the session
	exec(t, txn, ctx, "BEGIN")
	exec(t, undo, ctx, "BEGIN")
	exec(t, txn, ctx, "INSERT INTO "+n+" VALUES (100)")
	run(t, db, ctx, "INSERT INTO "+n+" VALUES (50)")
	token = writer.LastCommit()
	kill(t, env(t, "NUCLEUS_CLUSTER_PRIMARY_PID"))
	ok := false
	for i := 2; i < 5 && !ok; i++ {
		if _, err := writer.Exec(ctx, "INSERT INTO "+n+" VALUES ($1)", i); err != nil {
			t.Log("after the kill:", err)
		} else {
			ok = true
		}
	}
	if !ok || writer.Server() == servers[0] || writer.Role() != RolePrimary || writer.LastCommit() <= token {
		t.Fatal(ok, writer.Server(), writer.Role(), writer.LastCommit(), token)
	}
	// The transaction block went with its connection: the statement that
	// finds it gone fails, the next is refused (not run alone on the new
	// primary), the one after runs there.
	for i, code := range []string{"08006", "08007"} {
		_, err := txn.Exec(ctx, "INSERT INTO "+n+" VALUES ($1)", 101+i)
		fails(t, err, code)
	}
	exec(t, txn, ctx, "INSERT INTO "+n+" VALUES (103)")
	same(t, txn.Server(), writer.Server())
	// A ROLLBACK passes.
	_, err = undo.Exec(ctx, "INSERT INTO "+n+" VALUES (104)")
	fails(t, err, "08006")
	exec(t, undo, ctx, " rollback")
	same(t, one(t, writer, ctx, "SELECT count(*) FROM "+n+" WHERE id >= 100"), "1")
	// The pool's connection to the dead server is replaced before it is lent.
	run(t, db, ctx, "INSERT INTO "+n+" VALUES (51)")
	// The new primary alone: the last replica killed, it loses its lease
	// and refuses writes (25006).  A statement refused so runs again on the
	// primary looked for anew; there is none, and the error says that.
	lone := connect(url + "?failover_timeout=1.5")
	same(t, lone.Server(), writer.Server())
	pids := strings.Split(env(t, "NUCLEUS_CLUSTER_PIDS"), ",")
	for i := 1; i < 3; i++ {
		if servers[i] != writer.Server() {
			kill(t, pids[i])
		}
	}
	err = nil
	for i := 0; i < 100 && err == nil; i++ {
		_, err = lone.Exec(ctx, "INSERT INTO "+n+" VALUES ($1)", 1000+i)
		time.Sleep(100 * time.Millisecond)
	}
	if err == nil || ErrorCode(err) == "25006" {
		t.Error(err)
	}
	t.Log("alone:", err)
}

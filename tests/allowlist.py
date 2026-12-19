#!/usr/bin/env python3
"""Selective rowid allowlist pushdown and planner contract."""

from __future__ import annotations

import math
import sqlite3
import struct
import sys
import tempfile
from pathlib import Path


def connect(database: Path, extension: Path) -> sqlite3.Connection:
    connection = sqlite3.connect(database)
    connection.enable_load_extension(True)
    connection.load_extension(str(extension.resolve()))
    connection.enable_load_extension(False)
    return connection


def vector(rowid: int) -> bytes:
    state = rowid | 1
    values = []
    for _ in range(8):
        state ^= (state << 13) & 0xFFFFFFFFFFFFFFFF
        state ^= state >> 7
        state ^= (state << 17) & 0xFFFFFFFFFFFFFFFF
        state &= 0xFFFFFFFFFFFFFFFF
        values.append(((state >> 40) / float(1 << 23)) - 0.5)
    norm = math.sqrt(sum(value * value for value in values))
    return struct.pack("<8f", *(value / norm for value in values))


def search(
    connection: sqlite3.Connection,
    query: bytes,
    where: str | None,
    parameters: tuple[object, ...] = (),
    tail: str = "limit 10",
) -> list[tuple[int, float]]:
    predicate = f" and {where}" if where else ""
    return connection.execute(
        "select rowid, score from vectors "
        f"where embedding match ?{predicate} "
        f"order by score desc {tail}",
        (query, *parameters),
    ).fetchall()


def main() -> None:
    extension = Path(sys.argv[1])
    with tempfile.TemporaryDirectory(prefix="turbovec-allowlist-") as directory:
        database = Path(directory) / "allowlist.db"
        connection = connect(database, extension)
        connection.execute(
            "create table documents(id integer primary key, path text not null)"
        )
        connection.execute(
            "create virtual table vectors using turbovec0(dimensions=8, bit_width=4)"
        )
        with connection:
            connection.executemany(
                "insert into documents(id, path) values (?, ?)",
                ((rowid, f"notes/{rowid}.txt") for rowid in range(1, 257)),
            )
            connection.executemany(
                "insert into vectors(rowid, embedding) values (?, ?)",
                ((rowid, vector(rowid)) for rowid in range(1, 257)),
            )

        query = vector(10_001)
        full = search(connection, query, None, tail="limit 256")
        allowed = {rowid for rowid, _ in full[180:220]}
        with connection:
            connection.executemany(
                "update documents set path=? where id=?",
                ((f"config/{rowid}.yaml", rowid) for rowid in allowed),
            )
            # A content row without a vector is a normal stale allowlist entry.
            connection.execute(
                "insert into documents(id, path) values (9999, 'config/stale.yaml')"
            )

        predicate = (
            "rowid in (select id from documents where path glob '*.yaml')"
        )
        actual = search(connection, query, predicate)
        expected = full[180:190]
        assert [rowid for rowid, _ in actual] == [rowid for rowid, _ in expected]
        assert all(
            math.isclose(actual_score, expected_score, rel_tol=0.0, abs_tol=1e-6)
            for (_, actual_score), (_, expected_score) in zip(actual, expected)
        )
        # This fixture deliberately defeats a fixed 10x post-filter overfetch.
        assert not allowed.intersection(rowid for rowid, _ in full[:100])

        plan = connection.execute(
            "explain query plan select rowid, score from vectors "
            f"where embedding match ? and {predicate} "
            "order by score desc limit 10",
            (query,),
        ).fetchall()
        assert any("knn+rowid-allowlist" in row[3] for row in plan), plan

        assert search(
            connection, query, "rowid in (select id from documents where 0)"
        ) == []
        static_ids = tuple(rowid for rowid, _ in expected[:2])
        assert [
            row[0]
            for row in search(
                connection,
                query,
                "rowid in (?, ?, null, -1, 99999)",
                static_ids,
            )
        ] == list(static_ids)

        chosen = expected[0][0]
        assert search(connection, query, "rowid=?", (chosen,))[0][0] == chosen
        # All rowid restrictions apply before ranking, independent of the
        # order of the predicates. The best overall match is ineligible.
        best, other, last = (full[i][0] for i in (0, 40, 100))
        for a, b in (
            (f"rowid={other}", f"rowid in ({best},{other})"),
            (f"rowid in ({best},{other})", f"rowid in ({other},{last})"),
        ):
            for first, second in ((a, b), (b, a)):
                for extra, tail in ((" and k=1", ""), ("", "limit 1")):
                    result = search(connection, query, f"{first} and {second}{extra}", tail=tail)
                    assert [row[0] for row in result] == [other], (first, second, result)
        assert search(
            connection, query, f"rowid in ({best},{other}) and rowid in ({last},9999) and k=1",
            tail="",
        ) == []
        for predicate_null in ("rowid=?", "rowid in (?)"):
            assert search(connection, query, predicate_null, (None,)) == []
            assert connection.execute(
                f"select rowid from vectors where {predicate_null}", (None,)
            ).fetchall() == []
        assert [
            row[0]
            for row in search(
                connection, query, predicate, tail="limit 5 offset 3"
            )
        ] == [rowid for rowid, _ in full[183:188]]
        assert [
            row[0]
            for row in search(connection, query, f"k=10 and {predicate}", tail="")
        ] == [rowid for rowid, _ in expected]

        # When k is explicit, SQLite applies the outer ordering and page
        # boundaries to all k candidates, including a non-score ordering.
        page = connection.execute(
            "select rowid,k from vectors where embedding match ? "
            f"and k=10 and {predicate} order by rowid limit 3 offset 2", (query,)
        ).fetchall()
        assert page == [(rowid, 10) for rowid, _ in sorted(expected)[2:5]], page
        three = search(connection, query, "k=3", tail="")
        assert search(connection, query, "k=3", tail="limit 5 offset 2") == three[2:]
        assert search(connection, query, None, tail="limit -1 offset 250") == full[250:]
        assert search(connection, query, None, tail="limit 2 offset -1") == full[:2]
        assert search(connection, query, "k=0", tail="") == []

        # The vector is constant but k depends on the outer loop. The same
        # cursor is filtered repeatedly, including a zero-result iteration.
        connection.execute("create table sizes(n integer)")
        connection.executemany("insert into sizes values (?)", [(1,), (0,), (None,), (5,)])
        batch = connection.execute(
            "select sizes.n,v.rowid,v.k from vectors v join sizes on v.k=sizes.n "
            "where v.embedding match ? order by sizes.n,v.score desc,v.rowid", (query,)
        ).fetchall()
        assert batch == [
            (n, rowid, n) for n in (1, 5)
            for rowid, _ in sorted(
                search(connection, query, "k=?", (n,), tail=""),
                key=lambda row: (-row[1], row[0]),
            )
        ], batch

        connection.close()
        reopened = connect(database, extension)
        assert [row[0] for row in search(reopened, query, predicate)] == [
            rowid for rowid, _ in expected
        ]
        reopened.execute("delete from vectors where rowid=?", (expected[0][0],))
        reopened.commit()
        assert [row[0] for row in search(reopened, query, predicate)] == [
            rowid for rowid, _ in full[181:191]
        ]
        reopened.close()

    print("turbovec0 rowid allowlist pushdown passed")


if __name__ == "__main__":
    main()

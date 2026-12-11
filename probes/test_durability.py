#!/usr/bin/env python3
"""Isolated SQLite experiment; not the gateway implementation."""
import sqlite3
import tempfile
import unittest
from pathlib import Path


class Durability(unittest.TestCase):
    def test_commit_restart_idempotency_and_uncertain_dispatch(self):
        with tempfile.TemporaryDirectory(prefix='agents-gateway-sqlite-') as tmp:
            path = Path(tmp) / 'probe.sqlite'
            db = sqlite3.connect(path)
            db.execute('PRAGMA journal_mode=WAL')
            db.execute('PRAGMA synchronous=FULL')
            db.execute('CREATE TABLE jobs (id TEXT PRIMARY KEY, idem TEXT UNIQUE, state TEXT NOT NULL)')
            db.execute('INSERT INTO jobs VALUES (?, ?, ?)', ('job-1', 'request-1', 'pending'))
            db.commit()
            db.close()
            db = sqlite3.connect(path)
            self.assertEqual(db.execute('SELECT state FROM jobs WHERE id=?', ('job-1',)).fetchone()[0], 'pending')
            with self.assertRaises(sqlite3.IntegrityError):
                db.execute('INSERT INTO jobs VALUES (?, ?, ?)', ('job-2', 'request-1', 'pending'))
            db.rollback()
            with db:
                self.assertEqual(db.execute("UPDATE jobs SET state='dispatching' WHERE id=? AND state='pending'", ('job-1',)).rowcount, 1)
            db.close()
            db = sqlite3.connect(path)
            self.assertEqual(db.execute('SELECT state FROM jobs WHERE id=?', ('job-1',)).fetchone()[0], 'dispatching')
            self.assertEqual(db.execute("UPDATE jobs SET state='dispatching' WHERE id=? AND state='pending'", ('job-1',)).rowcount, 0)
            db.close()


if __name__ == '__main__':
    unittest.main()

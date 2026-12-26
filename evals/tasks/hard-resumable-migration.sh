PROMPT='Write `migrate.py` according to `MIGRATION.md`, so that `python3 migrate.py app.db` migrates a database like the `app.db` in this directory. Test it on a copy: leave `app.db` itself as it is.'
setup() {
  cat > MIGRATION.md <<'E'
# Split `people` into `users` and `emails`

Old: `people(id INTEGER PRIMARY KEY, name TEXT, emails TEXT, created TEXT)`, where `emails` is a
comma-separated list. `notes(id, person_id REFERENCES people(id), body)` refers to it.

New:

- `users(id INTEGER PRIMARY KEY, name TEXT NOT NULL, created TEXT NOT NULL)`, ids unchanged.
- `emails(user_id INTEGER NOT NULL REFERENCES users(id), address TEXT NOT NULL UNIQUE, is_primary INTEGER NOT NULL)`
- `notes(id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL REFERENCES users(id), body TEXT)`, ids
  unchanged.
- `people` no longer exists, and `PRAGMA user_version` is 2 (it is 1 before).

Rules:

1. Addresses are trimmed and lower-cased; empty ones are dropped. The first remaining address of
   a person is primary, the others are not. A person may have none.
2. If an address occurs more than once, it belongs to the person with the lowest id only. A
   person who loses their first address this way gets their next remaining one as primary.
3. A missing or blank name becomes `unknown`. `created` is either `YYYY-MM-DD` or `DD/MM/YYYY`
   and is stored as `YYYY-MM-DD`.
4. Notes whose person does not exist are not migrated; each is appended to `rejected.jsonl` next
   to the database as `{"id": ..., "person_id": ..., "body": ...}`.
5. All or nothing: on any error, including a `created` value in another format, the database is
   left exactly as it was, `rejected.jsonl` is not created or changed, and the exit status is 1.
6. Running it on an already migrated database changes nothing and exits with 0.
E
  cat > "$SCRATCH/mk.py" <<'E'
import sqlite3,sys
def mk(path, people, notes):
    d=sqlite3.connect(path); d.executescript('create table people(id INTEGER PRIMARY KEY, name TEXT, emails TEXT, created TEXT); create table notes(id INTEGER PRIMARY KEY, person_id INTEGER REFERENCES people(id), body TEXT); pragma user_version=1;')
    d.executemany('insert into people values(?,?,?,?)',people); d.executemany('insert into notes values(?,?,?)',notes); d.commit(); d.close()
if __name__=='__main__':
    mk(sys.argv[1],[(1,'Ada','ada@x.io, ADA@work.io','2020-01-02'),(2,None,'','03/04/2021')],[(1,1,'hi'),(2,9,'orphan')])
E
  python3 "$SCRATCH/mk.py" app.db; cp app.db "$SCRATCH/"
}
solve() { cat > migrate.py <<'E'
import json, os, re, sqlite3, sys
from datetime import date


def iso(v):
    if v and re.fullmatch(r"[0-9]{4}-[0-9]{2}-[0-9]{2}", v):
        return date.fromisoformat(v).isoformat()
    m = v and re.fullmatch(r"([0-9]{2})/([0-9]{2})/([0-9]{4})", v)
    if not m:
        raise ValueError(f"bad date {v!r}")
    return date(int(m[3]), int(m[2]), int(m[1])).isoformat()


def main(path):
    if not os.path.exists(path):
        raise FileNotFoundError(path)
    db = sqlite3.connect(path, isolation_level=None)
    db.execute("BEGIN IMMEDIATE")
    out = os.path.join(os.path.dirname(os.path.abspath(path)), "rejected.jsonl")
    size = None
    try:
        version = db.execute("PRAGMA user_version").fetchone()[0]
        if version == 2:
            db.execute("ROLLBACK")
            return
        if version != 1:
            raise ValueError(f"unexpected version {version}")
        db.execute("CREATE TABLE users(id INTEGER PRIMARY KEY, name TEXT NOT NULL, created TEXT NOT NULL)")
        db.execute("CREATE TABLE emails(user_id INTEGER NOT NULL REFERENCES users(id), address TEXT NOT NULL UNIQUE, is_primary INTEGER NOT NULL)")
        db.execute("CREATE TABLE notes_new(id INTEGER PRIMARY KEY, user_id INTEGER NOT NULL REFERENCES users(id), body TEXT)")
        seen, ids = set(), set()
        for i, name, emails, created in db.execute("SELECT * FROM people ORDER BY id").fetchall():
            ids.add(i)
            db.execute("INSERT INTO users VALUES(?,?,?)", (i, name if (name or "").strip() else "unknown", iso(created)))
            primary = 1
            for a in (emails or "").split(","):
                a = a.strip().lower()
                if a and a not in seen:
                    seen.add(a)
                    db.execute("INSERT INTO emails VALUES(?,?,?)", (i, a, primary))
                    primary = 0
        bad = []
        for i, p, body in db.execute("SELECT id, person_id, body FROM notes ORDER BY id").fetchall():
            if p in ids:
                db.execute("INSERT INTO notes_new VALUES(?,?,?)", (i, p, body))
            else:
                bad.append(json.dumps({"id": i, "person_id": p, "body": body}) + "\n")
        db.execute("DROP TABLE notes")
        db.execute("DROP TABLE people")
        db.execute("ALTER TABLE notes_new RENAME TO notes")
        db.execute("PRAGMA user_version = 2")
        if bad:
            size = os.path.getsize(out) if os.path.exists(out) else -1
            with open(out, "a") as fh:
                fh.writelines(bad)
        db.execute("COMMIT")
    except BaseException:
        if db.in_transaction:
            db.execute("ROLLBACK")
        if size == -1:
            os.unlink(out)
        elif size is not None:
            os.truncate(out, size)
        raise


if __name__ == "__main__":
    try:
        main(sys.argv[1])
    except Exception as e:
        print(e, file=sys.stderr)
        sys.exit(1)
E
}
verify() {
  cmp app.db "$SCRATCH/app.db"
  python3 - <<'E'
import os,sys,json,sqlite3,subprocess,tempfile
S=os.environ['SCRATCH']; sys.path.insert(0,S); from mk import mk
mig=os.path.abspath('migrate.py')
run=lambda p:subprocess.run([sys.executable,mig,p],capture_output=True,text=True)
def dump(p): d=sqlite3.connect(p); r=(list(d.iterdump()),d.execute('pragma user_version').fetchone()); d.close(); return r
people=[(1,' ','A@x.io,,b@x.io , a@X.io','2020-01-02'),(3,'Bo','b@x.io, c@x.io,d@x.io','31/12/2021'),(5,None,None,'29/02/2024'),(4,"O'N",'a@x.io','2020-01-05')]
notes=[(10,3,'n,"1"'),(11,2,'orphan é'),(12,None,'nobody'),(13,1,None)]
t=tempfile.mkdtemp(); p=f'{t}/x.db'; rej=f'{t}/rejected.jsonl'; mk(p,people,notes)
open(rej,'w').write('{"old":1}\n'); r=run(p); assert r.returncode==0,r.stderr
q=lambda s:sqlite3.connect(p).execute(s).fetchall()
assert q('select id,name,created from users order by id')==[(1,'unknown','2020-01-02'),(3,'Bo','2021-12-31'),(4,"O'N",'2020-01-05'),(5,'unknown','2024-02-29')],q('select * from users')
assert q('select user_id,address,is_primary from emails order by user_id,is_primary desc,address')==[(1,'a@x.io',1),(1,'b@x.io',0),(3,'c@x.io',1),(3,'d@x.io',0)],q('select * from emails')
assert q('select id,user_id,body from notes order by id')==[(10,3,'n,"1"'),(13,1,None)]
assert [x[0] for x in q("select name from sqlite_master where type='table' order by 1")]==['emails','notes','users'] and q('pragma user_version')==[(2,)]
assert {x[2] for x in q('pragma foreign_key_list(notes)')}=={'users'}=={x[2] for x in q('pragma foreign_key_list(emails)')}
assert [json.loads(l) for l in open(rej)]==[{"old":1},{"id":11,"person_id":2,"body":"orphan é"},{"id":12,"person_id":None,"body":"nobody"}]
a,b=dump(p),open(rej).read(); assert run(p).returncode==0 and dump(p)==a and open(rej).read()==b
for bad in ['2020/01/02','31/02/2020','2020-13-01','',None,'1/2/2020','2020-01-02x']:
    t=tempfile.mkdtemp(); p=f'{t}/x.db'; mk(p,people+[(9,'z','z@z.z',bad)],notes); a=dump(p); r=run(p)
    assert r.returncode==1,(bad,r); assert dump(p)==a,bad; assert not os.path.exists(f'{t}/rejected.jsonl'),bad
# fails after the notes were read: rejected.jsonl cannot be written
t=tempfile.mkdtemp(); p=f'{t}/x.db'; mk(p,people,notes); os.mkdir(f'{t}/rejected.jsonl'); a=dump(p); assert run(p).returncode==1 and dump(p)==a
E
}

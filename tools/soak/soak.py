#!/usr/bin/env python3
"""fleetly soak load generator (stdlib only). See README.md.
usage: soak.py BIN DATA_DIR OUT_CSV MINUTES [PORT]
Starts `BIN serve` itself, drives it, samples every 60 s, SIGTERMs it at the end,
restarts it once and checks the state is consistent."""
import http.client, json, os, random, re, signal, socket, subprocess, sys, threading, time, uuid, subprocess as sp

BIN, DATA, OUT, MIN = sys.argv[1], sys.argv[2], sys.argv[3], float(sys.argv[4])
PORT = int(sys.argv[5]) if len(sys.argv) > 5 else 17878
HOST = "127.0.0.1"
ENV = dict(os.environ, FLEETLY_SERVER_BIND=f"{HOST}:{PORT}", FLEETLY_SERVER_DATA_DIR=DATA,
           FLEETLY_CONFIG="/nonexistent", RUST_LOG="warn")
stop = threading.Event()
lock = threading.Lock()
status = {}          # (route-ish, status) -> count
send_lat = []        # (t, seconds) successful or not sends
errs5 = []           # first few 5xx bodies
claims_open = {}     # message_id -> claim time (for stuck-claim check)
logf = None

def req(method, path, token=None, body=None, raw=None, headers=None, timeout=40):
    c = http.client.HTTPConnection(HOST, PORT, timeout=timeout)
    h = dict(headers or {})
    if token: h["Authorization"] = "Bearer " + token
    data = raw
    if body is not None:
        data = json.dumps(body).encode(); h["Content-Type"] = "application/json"
    t0 = time.time()
    try:
        c.request(method, path, body=data, headers=h)
        r = c.getresponse(); b = r.read()
        st = r.status
    except Exception as e:
        st, b = 0, repr(e).encode()
    finally:
        c.close()
    key = (path.split("?")[0] if not path.startswith("/v1/attachments/") else "/v1/attachments/{id}", st)
    with lock:
        status[key] = status.get(key, 0) + 1
        if st >= 500 and len(errs5) < 20: errs5.append((path, st, b[:200]))
    try: j = json.loads(b) if b else None
    except Exception: j = None
    return st, j, time.time() - t0, b

def tokens(n):
    out = []
    for i in range(n):
        r = sp.run([BIN, "token", "create", f"soak{i}"], env=ENV, capture_output=True, text=True)
        m = re.search(r"flt_[A-Za-z0-9_-]{43}", r.stdout + r.stderr)
        out.append(m.group(0))
    return out

sessions = {}   # sid -> dict(live) for send targets
slock = threading.Lock()

class Bridge(threading.Thread):
    def __init__(self, itok, idx, life):
        super().__init__(daemon=True)
        self.itok, self.idx, self.life = itok, idx, life
    def reg(self, ext):
        st, j, _, _ = req("POST", "/v1/register", self.itok, {"harness": "claude", "machine": f"m{self.idx%4}",
            "alias": f"a{self.idx}", "external_id": ext, "capabilities": ["wake_idle", "steer_active", "reply_by_turn"]})
        return st, j
    def run(self):
        while not stop.is_set():
            ext = uuid.uuid4().hex
            st, j = self.reg(ext)
            if st != 200: time.sleep(1); continue
            tok, sid = j["session_token"], j["session_id"]
            with slock: sessions[sid] = tok
            end = time.time() + random.uniform(*self.life)
            lastbeat = 0; did_rebind = False
            while not stop.is_set() and time.time() < end:
                if time.time() - lastbeat > 6:
                    req("POST", "/v1/heartbeat", tok, {"alias": f"a{self.idx}", "activity": "idle"}); lastbeat = time.time()
                if not did_rebind and random.random() < 0.002:
                    # rebind while lease live: must be session_lease_held; then close + reregister same id
                    st2, _ = self.reg(ext); did_rebind = True
                    req("POST", "/v1/close", tok, {})
                    st3, j3 = self.reg(ext)
                    if st3 == 200: tok, sid = j3["session_token"], j3["session_id"]; sessions[sid] = tok
                    continue
                st, j, _, _ = req("POST", "/v1/claim", tok, {"wait_ms": 4000, "activity": "idle"})
                if st == 409: break
                if st == 200: self.handle(tok, sid, j)
            with slock: sessions.pop(sid, None)
            if random.random() < 0.7: req("POST", "/v1/close", tok, {})   # else: lease just expires
    def handle(self, tok, sid, j):
        m, a = j["message"], j["attempt"]; ids = {"attempt_id": a["id"], "verifier": a["verifier"]}
        r = random.random()
        if r < 0.07:
            req("POST", "/v1/release", tok, dict(ids, reason="busy")); return
        if r < 0.10: return                     # abandon claim: lease must expire server-side
        req("POST", "/v1/begin_dispatch", tok, ids)
        if r < 0.13: return                     # abandon in dispatching: dispatch timeout -> unknown
        ev = lambda: uuid.uuid4().hex
        req("POST", "/v1/report", tok, dict(ids, event_id=ev(), kind="delivered", turn="exclusive"))
        if m["attachments"]:
            req("GET", "/v1/attachments/" + m["attachments"][0]["id"], tok)
        if m["kind"] == "reply": return
        req("POST", "/v1/report", tok, dict(ids, event_id=ev(), kind="execution", state="running"))
        r2 = random.random()
        if r2 < 0.5:
            req("POST", "/v1/tools/reply_message", tok, {"in_reply_to": m["id"], "text": "ok " * 20, "idempotency_key": uuid.uuid4().hex})
            req("POST", "/v1/report", tok, dict(ids, event_id=ev(), kind="execution", state="succeeded"))
        elif r2 < 0.8:
            req("POST", "/v1/report", tok, dict(ids, event_id=ev(), kind="captured", text="captured", state="succeeded"))
        else:
            req("POST", "/v1/report", tok, dict(ids, event_id=ev(), kind="execution", state=random.choice(["cancelled", "failed"])))

def sender():
    while not stop.is_set():
        with slock: items = list(sessions.items())
        if len(items) < 2: time.sleep(0.5); continue
        (a, ta), (b, _) = random.sample(items, 2)
        body = {"to_session_id": b, "text": "hello " * random.randint(1, 200), "idempotency_key": uuid.uuid4().hex,
                "mode": random.choice(["queue", "queue", "steer"])}
        if random.random() < 0.08:
            blob = os.urandom(random.choice([100, 5000, 200000, 1_000_000]))
            st, j, _, _ = req("POST", "/v1/attachments?name=f.bin", ta, raw=blob,
                              headers={"Content-Type": "application/octet-stream"})
            if st == 201 and random.random() < 0.9: body["attachment_ids"] = [j["attachment_id"]]  # else orphan upload
        st, j, dt, _ = req("POST", "/v1/tools/send_message", ta, body)
        with lock: send_lat.append((time.time(), dt))
        if st == 200 and random.random() < 0.2:   # replay same key: duplicate
            req("POST", "/v1/tools/send_message", ta, body)
        if st == 200: req("POST", "/v1/tools/message_status", ta, {"message_id": j["message_id"]})
        if random.random() < 0.1: req("POST", "/v1/tools/list_sessions", ta, {"limit": 50})
        if random.random() < 0.1: req("POST", "/v1/tools/receive_messages", ta, {})
        time.sleep(random.uniform(0.1, 0.4))

def chaos():
    bogus = "fls_" + "A" * 43
    while not stop.is_set():
        req("POST", "/v1/heartbeat", bogus, {"alias": "x", "activity": "idle"})
        req("POST", "/v1/register", "flt_" + "B" * 43, {"harness": "x", "machine": "m", "alias": "a", "external_id": "e", "capabilities": []})
        req("POST", "/v1/claim", None, {})
        req("POST", "/v1/tools/send_message", bogus, {"to_session_id": "x", "text": "y"})
        req("POST", "/v1/heartbeat", None, raw=b"{not json")
        # abrupt disconnect mid long-poll
        with slock: items = list(sessions.values())
        for _ in range(3):
            if not items: break
            tok = random.choice(items)
            try:
                s = socket.create_connection((HOST, PORT), timeout=5)
                b = json.dumps({"wait_ms": 20000, "activity": "idle"}).encode()
                s.sendall(b"POST /v1/claim HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer " + tok.encode() +
                          b"\r\nContent-Type: application/json\r\nContent-Length: " + str(len(b)).encode() + b"\r\n\r\n" + b)
                time.sleep(random.uniform(0.05, 0.5)); s.close() if random.random() < .5 else s.setsockopt(socket.SOL_SOCKET, socket.SO_LINGER, b"\x01\x00\x00\x00\x00\x00\x00\x00"); s.close()
            except Exception: pass
        time.sleep(1)

def sh(cmd):
    return sp.run(cmd, shell=True, capture_output=True, text=True).stdout.strip()
def du(p):
    try:
        if os.path.isdir(p): return int(sh(f"du -sk '{p}'").split()[0]) * 1024
        return os.path.getsize(p)
    except Exception: return 0
def count_files(p):
    try: return len(os.listdir(p))
    except Exception: return 0

KEYS = ["fleetly_http_requests_total", "fleetly_http_request_duration_seconds_count"]
def sample(pid, t0, w):
    rss = sh(f"ps -o rss= -p {pid}"); thr = max(0, len(sh(f"ps -M -p {pid}").splitlines()) - 1)
    fds = len(sh(f"lsof -p {pid}").splitlines()) - 1
    st, _, _, b = req("GET", "/metrics")
    txt = b.decode(errors="replace") if st == 200 else ""
    tot = sum(float(l.rsplit(" ", 1)[1]) for l in txt.splitlines() if l.startswith("fleetly_http_requests_total"))
    s5 = sum(float(l.rsplit(" ", 1)[1]) for l in txt.splitlines() if l.startswith("fleetly_http_requests_total") and 'status="5' in l)
    other = ";".join(sorted({l.split("{")[0].split(" ")[0] for l in txt.splitlines() if l.startswith("fleetly_") and "http_request" not in l}))
    now = time.time()
    with lock: lat = sorted(d for t, d in send_lat if now - t < 60 and d > 0)
    p = lambda q: f"{lat[min(len(lat)-1, int(q*len(lat)))]*1000:.1f}" if lat else ""
    db = os.path.join(DATA, "fleetly.db")
    row = [int(now - t0), rss, thr, fds, du(db), du(db + "-wal"), du(os.path.join(DATA, "attachments")),
           count_files(os.path.join(DATA, "attachments")), int(tot), int(s5), p(.5), p(.99), len(lat), other]
    w.write(",".join(map(str, row)) + "\n"); w.flush()

def start():
    return subprocess.Popen([BIN, "serve"], env=ENV, stdout=open(DATA + ".log", "a"), stderr=subprocess.STDOUT)

def wait_ready():
    for _ in range(100):
        if req("GET", "/healthz")[0] == 200: return True
        time.sleep(0.2)
    return False

def main():
    global logf
    os.makedirs(DATA, exist_ok=True)
    srv = start(); assert wait_ready()
    itoks = tokens(4)
    t0 = time.time()
    w = open(OUT, "w")
    w.write("t_s,rss_kb,threads,fds,db_b,wal_b,att_dir_b,att_files,http_total,http_5xx,send_p50_ms,send_p99_ms,sends_in_min,other_metric_names\n")
    ths = [Bridge(itoks[i % 4], i, (120, 400) if i % 2 else (20, 90)) for i in range(16)]
    ths += [threading.Thread(target=sender, daemon=True) for _ in range(6)] + [threading.Thread(target=chaos, daemon=True)]
    for t in ths: t.start()
    nxt = t0
    while time.time() - t0 < MIN * 60:
        sample(srv.pid, t0, w); nxt += 60
        time.sleep(max(0, nxt - time.time()))
    sample(srv.pid, t0, w)
    stop.set(); time.sleep(6)
    # status before SIGTERM, via DB-independent API: /metrics + alive check
    srv.send_signal(signal.SIGTERM); t1 = time.time()
    try: rc = srv.wait(30)
    except subprocess.TimeoutExpired: rc = "TIMEOUT"; srv.kill()
    print("SIGTERM exit", rc, f"in {time.time()-t1:.2f}s; wal after = {du(os.path.join(DATA,'fleetly.db-wal'))}")
    srv = start(); ok = wait_ready(); print("restart ready", ok)
    print("readyz", req("GET", "/readyz")[0], "status cli:", sh(f"FLEETLY_SERVER_DATA_DIR={DATA} FLEETLY_SERVER_BIND={HOST}:{PORT} {BIN} status | head -30"))
    srv.send_signal(signal.SIGTERM); srv.wait(30)
    print("STATUS COUNTS:")
    for k in sorted(status): print(k, status[k])
    print("5xx samples", errs5)
main()

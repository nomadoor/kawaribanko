"""The daemon end to end: a real daemon process on a fake GPU, driven over its HTTP API and the
`kwb` command. Runs against the built binary: `cargo build`, then this file. KWB names another
binary (a release build, say)."""

import http.client
import json
import os
import shlex
import shutil
import socket
import subprocess
import sys
import tempfile
import time
import unittest
import urllib.error
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
KWB = os.environ.get("KWB") or str(ROOT / "target" / "debug" / "kwb")
# The messages these tests look for are the Japanese ones; EnglishTest checks the English.
os.environ["KAWARIBANKO_LANG"] = "ja"
OPENER = urllib.request.build_opener(urllib.request.ProxyHandler({}))


def free_port():
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        return s.getsockname()[1]


class UnixHTTP(http.client.HTTPConnection):
    """The CLI's door: the daemon's Unix socket."""
    def __init__(self, path: Path):
        super().__init__("localhost", timeout=2)
        self.path = str(path)

    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        self.sock.settimeout(self.timeout)
        self.sock.connect(self.path)


class Daemon:
    def __init__(self, home: Path, port: int, gpu: Path, lock: Path):
        self.home, self.port, self.gpu, self.lock = home, port, gpu, lock
        self.proc = None

    def env(self, **extra):
        return dict(os.environ, KAWARIBANKO_HOME=str(self.home), KAWARIBANKO_PORT=str(self.port),
                    KAWARIBANKO_FAKE_GPU=str(self.gpu), KAWARIBANKO_TICK="0.05", KAWARIBANKO_RESUME_AFTER="2",
                    KAWARIBANKO_STOP_AFTER="2", KAWARIBANKO_LOCK=str(self.lock),
                    KAWARIBANKO_TCP="1") | extra

    def start(self):
        self.proc = subprocess.Popen([KWB, "daemon"], env=self.env(),
                                     stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        until(lambda: isinstance(self.get("/status"), dict) and "gpu" in self.get("/status"))

    def kill(self):
        self.proc.kill()
        self.proc.wait()

    def call(self, method, path, body=None, headers=None, tcp=False):
        """Through the Unix socket, as the CLI talks; over TCP (the widget's door) when asked,
        and always with hand-made headers, which test the door's checks."""
        data = None if body is None else json.dumps(body).encode()
        if headers is None and not tcp:
            conn = UnixHTTP(self.home / "sock")
            try:
                secret = (self.home / "token").read_text().strip()
                conn.request(method, path, body=data, headers={"Content-Type": "application/json",
                                                               "X-Kawaribanko": secret})
                r = conn.getresponse()
                raw = r.read()
            except (OSError, ValueError, http.client.HTTPException):
                return None
            finally:
                conn.close()
            return json.loads(raw) if r.status == 200 else {"http_status": r.status}
        if headers is None:
            try:
                secret = (self.home / "token").read_text().strip()
            except (OSError, ValueError):  # not there yet, or not yet replaced
                return None
            headers = {"Content-Type": "application/json", "X-Kawaribanko": secret}
        req = urllib.request.Request(f"http://127.0.0.1:{self.port}{path}", data=data, method=method, headers=headers)
        try:
            with OPENER.open(req, timeout=2) as r:
                return json.loads(r.read())
        except urllib.error.HTTPError as e:
            return {"http_status": e.code}
        except OSError:
            return None

    def get(self, path):
        return self.call("GET", path)

    def post(self, path, body=None):
        return self.call("POST", path, body or {})

    def submit(self, cmd, **kw):
        return self.post("/jobs", dict(cmd=cmd, cwd="/tmp", env={"PATH": os.environ["PATH"]}, **kw))["id"]

    def job(self, job_id):
        return self.get(f"/jobs/{job_id}")


def until(cond, timeout=10.0):
    end = time.time() + timeout
    while time.time() < end:
        if cond():
            return
        time.sleep(0.05)
    raise AssertionError("condition not met in time")


class DaemonTest(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        tmp = Path(self.tmp.name)
        self.gpu = tmp / "gpu"
        self.gpu.write_text("0,500,24564")
        self.d = Daemon(tmp / "home", free_port(), self.gpu, tmp / "lock")
        self.d.start()
        until(lambda: self.d.get("/status")["gpu"]["state"] == "free")

    def tearDown(self):
        try:
            status = self.d.get("/status") or {}
            for j in status.get("running", []) + status.get("serving", []):
                self.d.post(f"/jobs/{j['id']}/cancel", {"force": True})
            # A server let go here must be gone before its daemon is.
            until(lambda: not any((self.d.get("/status") or {}).get(k) for k in ("running", "serving")))
        finally:
            if self.d.proc and self.d.proc.poll() is None:
                self.d.kill()  # never leave a daemon behind, even when the test broke
            self.tmp.cleanup()

    def state(self, job_id):
        return self.d.job(job_id)["state"]

    def test_jobs_run_one_at_a_time(self):
        a = self.d.submit(["sleep", "0.6"])
        b = self.d.submit(["true"])
        until(lambda: self.state(a) == "running")
        self.assertEqual(self.state(b), "queued")
        until(lambda: self.state(b) == "done")
        self.assertGreaterEqual(self.d.job(b)["started_at"], self.d.job(a)["ended_at"])

    def test_exit_code_is_kept_and_nonzero_fails(self):
        a = self.d.submit(["sh", "-c", "exit 3"])
        until(lambda: self.state(a) == "failed")
        self.assertEqual(self.d.job(a)["exit_code"], 3)

    def test_hold_stops_new_starts_until_release(self):
        self.d.post("/hold")
        a = self.d.submit(["true"])
        time.sleep(0.5)
        self.assertEqual(self.state(a), "queued")
        self.d.post("/release")
        until(lambda: self.state(a) == "done")

    def test_outside_gpu_use_keeps_jobs_waiting(self):
        self.gpu.write_text("90,500,24564")
        until(lambda: self.d.get("/status")["gpu"]["state"] == "outside")
        a = self.d.submit(["true"])
        time.sleep(0.5)
        self.assertEqual(self.state(a), "queued")
        self.assertIsNone(self.d.get("/status")["queue"][0]["starts_in"])  # not "0 seconds"
        self.gpu.write_text("0,500,24564")
        until(lambda: self.state(a) == "done")

    def test_work_a_job_leaves_running_holds_the_next(self):
        # It only followed work that goes on elsewhere (a container): the card stays busy.
        a = self.d.submit(["sh", "-c", f"sleep 0.3; echo 90,500,24564 > {self.gpu}"])
        b = self.d.submit(["true"])
        until(lambda: self.state(a) == "done")
        time.sleep(0.5)
        self.assertEqual(self.state(b), "queued")
        self.gpu.write_text("0,500,24564")
        until(lambda: self.state(b) == "done")

    def test_memory_a_job_leaves_held_is_told(self):
        a = self.d.submit(["sh", "-c", f"sleep 0.4; echo 0,16000,24564 > {self.gpu}; sleep 0.3"])
        until(lambda: self.state(a) == "done")
        self.assertGreaterEqual(self.d.job(a)["vram_left"], 15000)
        self.assertIn("増えたまま", self.kwb("show", str(a)).stdout)
        self.gpu.write_text("0,500,24564")
        b = self.d.submit(["sleep", "0.3"])
        until(lambda: self.state(b) == "done")
        self.assertIsNone(self.d.job(b)["vram_left"])

    def test_unreadable_gpu_keeps_jobs_waiting(self):
        self.gpu.write_text("none")
        until(lambda: self.d.get("/status")["gpu"]["state"] == "unmeasurable")
        a = self.d.submit(["true"])
        time.sleep(0.5)
        self.assertEqual(self.state(a), "queued")

    def test_the_turn_is_returned_only_when_child_processes_are_gone(self):
        a = self.d.submit(["sh", "-c", "sleep 0.8 & exit 0"])
        b = self.d.submit(["true"])
        until(lambda: self.state(a) == "running")
        time.sleep(0.4)
        self.assertEqual(self.state(a), "running")
        self.assertEqual(self.state(b), "queued")
        until(lambda: self.state(b) == "done")

    def test_a_restarted_daemon_adopts_a_running_job(self):
        a = self.d.submit(["sleep", "1.5"])
        b = self.d.submit(["true"])
        until(lambda: self.state(a) == "running")
        self.d.kill()
        self.d.start()
        self.assertEqual(self.state(a), "running")
        self.assertEqual(self.state(b), "queued")
        until(lambda: self.state(a) == "done")  # the supervisor left the exit code behind
        until(lambda: self.state(b) == "done")

    def test_owner_reorders_the_queue(self):
        self.d.post("/hold")
        a = self.d.submit(["true"])
        b = self.d.submit(["true"])
        v = self.d.get("/status")["version"]
        self.assertTrue(self.d.post("/move", {"id": b, "top": True, "version": v})["ok"])
        status = self.d.get("/status")
        self.assertEqual([j["id"] for j in status["queue"]], [b, a])
        self.assertEqual(status["mode"], "manual")
        self.assertFalse(self.d.post("/move", {"id": a, "top": True, "version": v})["ok"])  # stale view

    def test_cancel_a_running_job(self):
        a = self.d.submit(["sleep", "30"])
        until(lambda: self.state(a) == "running")
        self.d.post(f"/jobs/{a}/cancel")
        until(lambda: self.state(a) == "cancelled")

    def test_requests_without_the_owner_secret_or_from_a_browser_are_refused(self):
        secret = (self.d.home / "token").read_text().strip()
        body = {"cmd": ["true"], "cwd": "/tmp"}
        for headers in ({"Content-Type": "text/plain"},
                        {"X-Kawaribanko": "1"},
                        {"X-Kawaribanko": secret, "Host": "evil.example:7419"},
                        {"X-Kawaribanko": secret, "Origin": "http://127.0.0.1:7419"},
                        {"X-Kawaribanko": secret, "Sec-Fetch-Mode": "cors"}):
            self.assertEqual(self.d.call("POST", "/jobs", body, headers=headers), {"http_status": 403}, headers)
        self.assertEqual(oct((self.d.home / "token").stat().st_mode & 0o777), "0o600")

    def test_only_one_daemon_runs(self):
        other = subprocess.run([KWB, "daemon"], timeout=10,
                               env=self.d.env(KAWARIBANKO_PORT=str(free_port())), capture_output=True, text=True)
        self.assertNotEqual(other.returncode, 0)
        self.assertIn("another daemon", other.stderr)

    def test_a_child_that_moves_to_its_own_session_still_holds_the_turn(self):
        a = self.d.submit(["sh", "-c", "setsid sleep 0.8 & exit 0"])
        b = self.d.submit(["true"])
        until(lambda: self.state(a) == "running")
        time.sleep(0.4)
        self.assertEqual(self.state(b), "queued")
        until(lambda: self.state(b) == "done")

    def test_bad_submissions_are_refused(self):
        self.assertEqual(self.d.post("/jobs", {"cmd": ["true"], "eta": "soon"}), {"http_status": 400})
        self.assertEqual(self.d.post("/jobs", {"cmd": ["true"], "after": 999}), {"http_status": 400})

    def test_a_resent_submission_is_the_same_job(self):
        self.d.post("/hold")
        a = self.d.submit(["true"], submit_id="abc")
        self.assertEqual(self.d.submit(["true"], submit_id="abc"), a)
        self.assertEqual(len(self.d.get("/status")["queue"]), 1)

    def test_move_before_a_job_that_left_the_queue_fails(self):
        self.d.post("/hold")
        a = self.d.submit(["true"])
        v = self.d.get("/status")["version"]
        self.assertFalse(self.d.post("/move", {"id": a, "before": 999, "version": v})["ok"])
        self.assertEqual(self.d.get("/status")["mode"], "auto")

    def test_a_group_moves_at_once_or_not_at_all(self):
        self.d.post("/hold")
        a, b, c, d = (self.d.submit(["true"]) for _ in range(4))
        v = self.d.get("/status")["version"]
        self.assertTrue(self.d.post("/move", {"ids": [c, d], "before": a, "version": v})["ok"])
        status = self.d.get("/status")
        self.assertEqual([j["id"] for j in status["queue"]], [c, d, a, b])
        self.assertEqual(status["version"], v + 1)  # one change, not one per job
        v = status["version"]
        for bad in ({"ids": [a, 999], "last": True}, {"ids": [a, b], "before": b}, {"ids": [a, a], "last": True},
                    {"ids": [], "last": True}, {"ids": [a, "x"], "last": True}):
            self.assertFalse(self.d.post("/move", dict(bad, version=v))["ok"], bad)
        self.assertEqual([j["id"] for j in self.d.get("/status")["queue"]], [c, d, a, b])

    def test_a_move_made_against_an_order_that_changed_is_refused(self):
        self.d.post("/hold")
        a, b, c = (self.d.submit(["true"]) for _ in range(3))
        v = self.d.get("/status")["version"]
        # The auto order can change with time alone, without a new version: the caller says
        # what order it looked at, and a different one now refuses the move.
        self.assertFalse(self.d.post("/move", {"ids": [a], "last": True, "version": v, "order": [b, a, c]})["ok"])
        self.assertEqual(self.d.get("/status")["mode"], "auto")
        self.assertTrue(self.d.post("/move", {"ids": [a], "last": True, "version": v, "order": [a, b, c]})["ok"])
        self.assertEqual([j["id"] for j in self.d.get("/status")["queue"]], [b, c, a])

    def test_a_job_whose_dependency_failed_is_dropped_even_on_hold(self):
        a = self.d.submit(["false"])
        until(lambda: self.state(a) == "failed")
        self.d.post("/hold")
        b = self.d.submit(["true"], after=a)
        until(lambda: self.state(b) == "cancelled")

    def test_estimate_comes_from_earlier_runs_of_the_same_key(self):
        a = self.d.submit(["sleep", "0.3"], key="nap")
        until(lambda: self.state(a) == "done")
        self.d.post("/hold")
        b = self.d.submit(["sleep", "0.3"], key="nap")
        q = self.d.get("/status")["queue"][0]
        self.assertEqual(q["id"], b)
        self.assertEqual(q["estimate"]["source"], "history")
        self.assertAlmostEqual(q["estimate"]["seconds"], 0.3, delta=0.25)

    def test_a_leader_that_drops_the_token_still_holds_the_turn(self):
        a = self.d.submit(["env", "-i", "/bin/sleep", "0.8"])
        b = self.d.submit(["true"])
        until(lambda: self.state(a) == "running")
        time.sleep(0.5)
        self.assertEqual(self.state(b), "queued")
        until(lambda: self.state(b) == "done")
        self.assertEqual(self.state(a), "done")

    def test_after_a_restart_a_leader_without_the_token_is_still_found(self):
        a = self.d.submit(["env", "-i", "/bin/sleep", "1.5"])
        b = self.d.submit(["true"])
        until(lambda: self.state(a) == "running")
        self.d.kill()
        self.d.start()
        time.sleep(0.4)
        self.assertEqual(self.state(a), "running")
        self.assertEqual(self.state(b), "queued")
        until(lambda: self.state(b) == "done")

    def test_cancel_is_sent_again_until_the_job_is_gone(self):
        script = ("import signal, time; signal.signal(15, signal.SIG_IGN); time.sleep(0.5);"
                  " signal.signal(15, signal.SIG_DFL); time.sleep(30)")
        a = self.d.submit([sys.executable, "-c", script])
        until(lambda: self.state(a) == "running")
        time.sleep(0.2)
        self.d.post(f"/jobs/{a}/cancel")
        until(lambda: self.state(a) == "cancelled", timeout=5)

    def test_an_empty_origin_or_secret_is_refused(self):
        import http.client
        secret = (self.d.home / "token").read_text().strip()
        for headers in ({"X-Kawaribanko": secret, "Origin": ""}, {"X-Kawaribanko": ""}):
            c = http.client.HTTPConnection("127.0.0.1", self.d.port, timeout=2)
            c.putrequest("GET", "/status")
            for k, v in headers.items():
                c.putheader(k, v)
            c.endheaders()
            self.assertEqual(c.getresponse().status, 403, headers)
            c.close()

    def test_a_damaged_token_file_is_replaced(self):
        self.d.kill()
        (self.d.home / "token").write_text("")
        self.d.start()
        secret = (self.d.home / "token").read_text().strip()
        self.assertEqual(len(secret), 64)
        self.assertEqual(oct((self.d.home / "token").stat().st_mode & 0o777), "0o600")

    def test_a_negative_content_length_is_refused(self):
        import http.client
        secret = (self.d.home / "token").read_text().strip()
        c = http.client.HTTPConnection("127.0.0.1", self.d.port, timeout=2)
        c.putrequest("POST", "/jobs")
        c.putheader("X-Kawaribanko", secret)
        c.putheader("Content-Length", "-1")
        c.endheaders()
        self.assertEqual(c.getresponse().status, 400)
        c.close()

    def test_a_huge_estimate_is_refused_and_status_survives(self):
        self.assertEqual(self.d.post("/jobs", {"cmd": ["true"], "eta": 1e308}), {"http_status": 400})
        self.d.post("/hold")
        for _ in range(2):
            self.d.submit(["true"], eta=30 * 24 * 3600)
        self.assertEqual(len(self.d.get("/status")["queue"]), 2)

    def test_an_orphan_without_the_token_still_holds_the_turn(self):
        a = self.d.submit(["sh", "-c", "env -i /bin/sh -c '/bin/sleep 1 &'; exit 0"])
        b = self.d.submit(["true"])
        until(lambda: self.state(a) == "running")
        time.sleep(0.6)
        self.assertEqual(self.state(b), "queued")
        until(lambda: self.state(b) == "done")
        self.assertEqual(self.state(a), "done")

    def test_a_token_file_open_to_others_or_not_text_is_replaced(self):
        for content, mode in ((b"\xff\xfe" * 32, 0o600), (b"a" * 64, 0o644)):
            self.d.kill()
            token = self.d.home / "token"
            token.write_bytes(content)
            token.chmod(mode)
            self.d.start()
            self.assertNotEqual(token.read_bytes(), content)
            self.assertEqual(oct(token.stat().st_mode & 0o777), "0o600")

    def test_a_huge_integer_estimate_is_refused(self):
        self.assertEqual(self.d.post("/jobs", {"cmd": ["true"], "eta": 10 ** 400}), {"http_status": 400})

    def test_a_body_shorter_than_its_length_is_refused(self):
        import http.client
        secret = (self.d.home / "token").read_text().strip()
        c = http.client.HTTPConnection("127.0.0.1", self.d.port, timeout=2)
        c.putrequest("POST", "/hold")
        c.putheader("X-Kawaribanko", secret)
        c.putheader("Content-Length", "100")
        c.endheaders()
        c.send(b"{}")
        c.sock.shutdown(socket.SHUT_WR)
        self.assertEqual(c.getresponse().status, 400)
        c.close()
        self.assertFalse(self.d.get("/status")["hold"])

    def test_the_cli_talks_over_the_socket_in_the_state_folder(self):
        out = subprocess.run([KWB, "status", "--json"], env=self.d.env(),
                             capture_output=True, text=True, timeout=10)
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertIn("queue", json.loads(out.stdout))
        self.assertEqual(oct((self.d.home / "sock").stat().st_mode & 0o777), "0o600")

    def kwb(self, *args, timeout=15):
        return subprocess.run([KWB, *args], env=self.d.env(),
                              capture_output=True, text=True, timeout=timeout, stdin=subprocess.DEVNULL)

    def test_a_forced_stop_kills_a_loop_that_keeps_starting_children(self):
        a = self.d.submit(["sh", "-c", "trap '' TERM; while :; do sleep 0.2; done"])
        until(lambda: self.state(a) == "running")
        self.d.post(f"/jobs/{a}/cancel", {"force": True})
        until(lambda: self.state(a) == "cancelled")

    def test_wait_returns_the_jobs_exit_code_or_75_while_it_still_runs(self):
        a = self.d.submit(["sh", "-c", "sleep 2.5; exit 4"])
        self.assertEqual(self.kwb("wait", str(a), "--timeout", "1s").returncode, 75)
        self.assertEqual(self.kwb("wait", str(a)).returncode, 4)

    def test_run_past_its_wait_limit_leaves_the_job_running(self):
        out = self.kwb("run", "--wait-limit", "1s", "--", "sleep", "3")
        self.assertEqual(out.returncode, 75, out.stderr)
        self.assertIn("kwb wait", out.stderr)
        self.assertEqual(self.d.get("/status")["running"][0]["cmd"], ["sleep", "3"])

    def test_stopping_run_while_queued_cancels_but_while_running_only_detaches(self):
        self.d.post("/hold")
        cli = subprocess.Popen([KWB, "run", "--", "sleep", "30"],
                               env=self.d.env(), stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                               stderr=subprocess.DEVNULL)
        until(lambda: len(self.d.get("/status")["queue"]) == 1)
        job = self.d.get("/status")["queue"][0]["id"]
        time.sleep(0.5)
        cli.terminate()
        self.assertEqual(cli.wait(timeout=10), 130)
        self.assertEqual(self.state(job), "cancelled")
        self.d.post("/release")
        cli = subprocess.Popen([KWB, "run", "--", "sleep", "30"],
                               env=self.d.env(), stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL,
                               stderr=subprocess.DEVNULL)
        until(lambda: len(self.d.get("/status")["running"]) == 1)
        job = self.d.get("/status")["running"][0]["id"]
        time.sleep(0.5)
        cli.terminate()
        self.assertEqual(cli.wait(timeout=10), 75)
        self.assertEqual(self.state(job), "running")

    def test_cancel_force_kills_a_job_that_ignores_sigterm(self):
        a = self.d.submit([sys.executable, "-c", "import signal, time; signal.signal(15, signal.SIG_IGN); time.sleep(30)"])
        until(lambda: self.state(a) == "running")
        time.sleep(0.8)  # let Python start and ignore SIGTERM
        self.assertEqual(self.d.post(f"/jobs/{a}/cancel")["result"], "stopping")
        time.sleep(0.5)
        self.assertEqual(self.state(a), "running")
        self.d.post(f"/jobs/{a}/cancel", {"force": True})
        until(lambda: self.state(a) == "cancelled", timeout=5)
        self.assertEqual(self.d.post("/jobs/999/cancel")["result"], "missing")
        self.assertEqual(self.d.post(f"/jobs/{a}/cancel")["result"], "ended")

    def test_move_last_and_the_hand_order_ends_with_the_queue(self):
        self.d.post("/hold")
        a = self.d.submit(["true"])
        b = self.d.submit(["true"])
        v = self.d.get("/status")["version"]
        self.assertTrue(self.d.post("/move", {"id": a, "last": True, "version": v})["ok"])
        self.assertEqual([j["id"] for j in self.d.get("/status")["queue"]], [b, a])
        self.d.post("/release")
        until(lambda: self.d.get("/status")["mode"] == "auto")

    def feed(self):
        """The widget's line: `kwb feed`, JSON lines both ways."""
        proc = subprocess.Popen([KWB, "feed"], env=self.d.env(), stdin=subprocess.PIPE, stdout=subprocess.PIPE,
                                stderr=subprocess.DEVNULL, text=True, bufsize=1)
        self._feed_bufs = getattr(self, "_feed_bufs", {})
        def close():
            if proc.poll() is None:
                proc.kill()
            proc.wait()
            proc.stdin.close()
            proc.stdout.close()
        self.addCleanup(close)
        return proc

    def next_line(self, proc, want, timeout=5):
        """The first line that `want` takes, failing after `timeout` even when feed stops in the
        middle of a line: bytes are read as they come and lines are cut here."""
        import select
        buf = self._feed_bufs.setdefault(proc.pid, bytearray())
        fd = proc.stdout.fileno()
        end = time.monotonic() + timeout
        while True:
            while b"\n" in buf:
                i = buf.index(b"\n")
                line = bytes(buf[:i]); del buf[:i + 1]
                msg = json.loads(line)
                if want(msg):
                    return msg
            left = end - time.monotonic()
            if left <= 0 or not select.select([fd], [], [], left)[0]:
                break
            chunk = os.read(fd, 65536)
            if not chunk:
                break
            buf.extend(chunk)
        raise AssertionError("no such line from feed")

    def test_an_order_sent_just_before_leaving_is_still_answered(self):
        self.d.post("/hold")
        proc = self.feed()
        self.next_line(proc, lambda m: "status" in m)
        proc.stdin.write(json.dumps({"id": 5, "op": "release"}) + "\n")
        proc.stdin.close()
        self.assertEqual(self.next_line(proc, lambda m: "reply" in m)["reply"], {"id": 5, "ok": True})
        self.assertEqual(proc.wait(timeout=5), 0)
        self.assertFalse(self.d.get("/status")["hold"])

    def test_feed_refuses_bad_orders_and_goes_on(self):
        proc = self.feed()
        proc.stdin.write("x" * 70000 + "\n")
        self.assertIn("longer", self.next_line(proc, lambda m: "reply" in m)["reply"]["error"])
        proc.stdin.write(json.dumps({"id": 3, "op": "move", "ids": [1], "before": "x", "version": 1}) + "\n")
        self.assertFalse(self.next_line(proc, lambda m: "reply" in m)["reply"]["ok"])
        proc.stdin.write(json.dumps({"id": 4, "op": "move", "ids": [1], "version": 1}) + "\n")  # no before
        self.assertIn("before", self.next_line(proc, lambda m: "reply" in m)["reply"]["error"])
        self.next_line(proc, lambda m: "status" in m)  # still feeding

    def test_feed_ends_when_the_widget_stops_reading_and_leaves(self):
        proc = self.feed()
        self.next_line(proc, lambda m: "status" in m)
        proc.stdin.close()  # left, without reading the rest
        self.assertEqual(proc.wait(timeout=5), 0)

    def test_feed_sends_the_status_and_takes_the_owners_buttons(self):
        proc = self.feed()
        first = self.next_line(proc, lambda m: "status" in m)
        self.assertFalse(first["status"]["hold"])
        proc.stdin.write(json.dumps({"id": 1, "op": "hold"}) + "\n")
        reply = self.next_line(proc, lambda m: "reply" in m)
        self.assertEqual(reply["reply"], {"id": 1, "ok": True})
        self.next_line(proc, lambda m: "status" in m and m["status"]["hold"])
        proc.stdin.write(json.dumps({"id": 2, "op": "nonsense"}) + "\n")
        reply = self.next_line(proc, lambda m: "reply" in m)
        self.assertFalse(reply["reply"]["ok"])
        self.assertTrue(reply["reply"]["error"])
        proc.stdin.close()  # the widget went away
        self.assertEqual(proc.wait(timeout=5), 0)

    def test_feed_ends_with_an_error_when_the_daemon_is_gone(self):
        proc = self.feed()
        self.next_line(proc, lambda m: "status" in m)
        self.d.kill()
        self.assertIn("error", self.next_line(proc, lambda m: "error" in m))
        self.assertEqual(proc.wait(timeout=5), 1)

    def test_feed_moves_a_group_of_jobs_together(self):
        self.d.post("/hold")
        a, b, c, d = (self.d.submit(["true"], label=x) for x in "abcd")
        v = self.d.get("/status")["version"]
        proc = self.feed()
        proc.stdin.write(json.dumps({"id": 7, "op": "move", "ids": [c, d], "before": a, "version": v}) + "\n")
        self.assertTrue(self.next_line(proc, lambda m: "reply" in m)["reply"]["ok"])
        self.assertEqual([j["id"] for j in self.d.get("/status")["queue"]], [c, d, a, b])
        v = self.d.get("/status")["version"]
        proc.stdin.write(json.dumps({"id": 8, "op": "move", "ids": [c], "before": None, "version": v}) + "\n")
        self.assertTrue(self.next_line(proc, lambda m: "reply" in m)["reply"]["ok"])
        self.assertEqual([j["id"] for j in self.d.get("/status")["queue"]], [d, a, b, c])
        proc.stdin.write(json.dumps({"id": 9, "op": "move", "ids": [a], "before": b, "version": v}) + "\n")
        self.assertFalse(self.next_line(proc, lambda m: "reply" in m)["reply"]["ok"])  # an old look

    def test_a_dropped_job_says_why_and_shows_among_recent(self):
        a = self.d.submit(["false"])
        b = self.d.submit(["true"], after=a)
        until(lambda: self.state(b) == "cancelled")
        self.assertIn(f"#{a}", self.d.job(b)["reason"])
        self.assertIn(b, [j["id"] for j in self.d.get("/status")["recent"]])
        out = self.kwb("show", str(b))
        self.assertIn("取り消された", out.stdout)

    def test_logs_shows_the_jobs_output(self):
        a = self.d.submit(["sh", "-c", "echo one; echo two"])
        until(lambda: self.state(a) == "done")
        out = self.kwb("logs", str(a), "--tail", "1")
        self.assertEqual(out.stdout, "two\n")

    def test_the_environment_is_not_kept_once_the_job_started(self):
        import sqlite3
        a = self.d.post("/jobs", {"cmd": ["sleep", "0.3"], "cwd": "/tmp",
                                  "env": {"PATH": os.environ["PATH"], "API_KEY": "secret-value"}})["id"]
        until(lambda: self.state(a) in ("running", "done"))
        db = sqlite3.connect(self.d.home / "kawaribanko.db")
        self.assertEqual(db.execute("SELECT env FROM jobs WHERE id=?", (a,)).fetchone()[0], "{}")
        db.close()

    def test_reaching_the_wait_limit_while_waiting_does_not_cancel(self):
        self.d.post("/hold")
        out = self.kwb("run", "--wait-limit", "1s", "--", "true")
        self.assertEqual(out.returncode, 75, out.stderr)
        self.assertEqual(len(self.d.get("/status")["queue"]), 1)

    def test_force_kills_children_that_dropped_the_token(self):
        pidfile = Path(self.tmp.name) / "child.pid"
        script = f"env -i /bin/sh -c 'trap \"\" TERM; echo $$ > {pidfile}; exec /bin/sleep 30' & wait"
        a = self.d.submit(["sh", "-c", script])
        until(lambda: pidfile.exists() and pidfile.read_text().strip())
        child = int(pidfile.read_text())
        self.d.post(f"/jobs/{a}/cancel", {"force": True})
        until(lambda: self.state(a) == "cancelled", timeout=5)
        self.assertFalse(Path(f"/proc/{child}").exists() and "Z" not in Path(f"/proc/{child}/stat").read_text().split()[2])

    def test_bad_fields_are_refused(self):
        for body in ({"cmd": ["echo", "a\u0000b"]}, {"cmd": ["true"], "after": True},
                     {"cmd": ["true"], "cwd": 5}, {"cmd": ["true"], "label": ["x"]}):
            self.assertEqual(self.d.post("/jobs", body), {"http_status": 400}, body)
        self.d.post("/hold")
        a = self.d.submit(["true"], submit_id="")
        b = self.d.submit(["true"], submit_id="")
        self.assertNotEqual(a, b)

    def test_the_tcp_door_does_not_take_jobs(self):
        self.assertEqual(self.d.call("POST", "/jobs", {"cmd": ["true"]}, tcp=True), {"http_status": 403})
        self.assertIn("queue", self.d.call("GET", "/status", tcp=True))

    def test_jobs_get_the_callers_umask_not_the_daemons(self):
        a = self.d.submit(["sh", "-c", "umask"])
        until(lambda: self.state(a) == "done")
        mask = os.umask(0)
        os.umask(mask)
        self.assertEqual(int(Path(self.d.job(a)["log"]).read_text().split()[-1], 8), mask)

    def test_logs_tail_zero_and_a_closed_pipe(self):
        a = self.d.submit(["sh", "-c", "printf 'x\\ny'; for i in 1 2 3 4 5 6 7 8; do echo $i; sleep 0.5; done"])
        until(lambda: self.state(a) == "running" and Path(self.d.job(a)["log"]).stat().st_size > 0)
        self.assertEqual(self.kwb("logs", str(a), "--tail", "0").stdout, "")
        self.assertNotEqual(self.kwb("logs", str(a), "--tail", "-1").returncode, 0)
        began = time.monotonic()
        head = subprocess.run(f"{shlex.quote(KWB)} logs {a} -f --timeout 0 | head -c 1",
                              shell=True, env=self.d.env(), capture_output=True, text=True, timeout=15)
        self.assertEqual(head.stdout, "x")
        # It goes on waiting for the job's end without copying, then gives its exit code.
        self.assertGreater(time.monotonic() - began, 1)
        self.assertEqual(self.state(a), "done")

    def test_zero_means_no_limit(self):
        out = self.kwb("wait", str(self.d.submit(["true"])), "--timeout", "0")
        self.assertEqual(out.returncode, 0, out.stderr)

    def test_a_stuck_reader_does_not_hold_run_past_its_limit_or_a_stop(self):
        loud = ["sh", "-c", "yes kawaribanko | head -c 3000000; sleep 20"]
        for stop in (False, True):
            limit = [] if stop else ["--wait-limit", "2s"]
            cli = subprocess.Popen([KWB, "run", *limit, "--", *loud],
                                   env=self.d.env(), stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                                   stderr=subprocess.DEVNULL)  # stdout is never read
            until(lambda: any(j["cmd"] == loud for j in self.d.get("/status")["running"]))
            time.sleep(1)
            if stop:
                cli.terminate()
            self.assertEqual(cli.wait(timeout=6), 75)
            cli.stdout.close()
            job = self.d.get("/status")["running"][0]["id"]
            self.d.post(f"/jobs/{job}/cancel", {"force": True})
            until(lambda: not self.d.get("/status")["running"])

    def test_an_empty_submit_id_is_still_one_job_per_run(self):
        out = self.kwb("run", "--submit-id", "", "--", "true")
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertEqual(len(self.d.get("/status")["recent"]), 1)

    def test_logs_follow_into_a_closed_pipe_still_waits_for_a_big_log(self):
        a = self.d.submit(["sh", "-c", "head -c 300000 /dev/zero | tr '\\0' x; echo; sleep 1.5; exit 3"])
        until(lambda: self.state(a) == "running" and Path(self.d.job(a)["log"]).stat().st_size > 200000)
        head = subprocess.run(f"{shlex.quote(KWB)} logs {a} -f --timeout 0 | head -c 1; exit ${{PIPESTATUS[0]}}",
                              shell=True, executable="/bin/bash", env=self.d.env(), capture_output=True,
                              text=True, timeout=15)
        self.assertEqual((head.stdout, head.returncode), ("x", 3))

    def test_a_misspelled_option_is_refused_not_queued(self):
        out = self.kwb("run", "--lightt", "--", "true")
        self.assertNotEqual(out.returncode, 0)
        self.assertEqual(self.d.get("/status")["recent"], [])

    def test_status_into_a_closed_pipe_ends_quietly(self):
        out = subprocess.run(f"{shlex.quote(KWB)} status | head -c 1", shell=True, env=self.d.env(),
                             capture_output=True, text=True, timeout=10)
        self.assertNotIn("panicked", out.stderr)

    def test_the_cli_returns_130_for_a_cancelled_job(self):
        cli = subprocess.Popen([KWB, "run", "--", "sleep", "30"],
                               env=self.d.env(), stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        until(lambda: any(j["cmd"] == ["sleep", "30"] for j in self.d.get("/status")["running"]))
        job_id = self.d.get("/status")["running"][0]["id"]
        self.d.post(f"/jobs/{job_id}/cancel")
        self.assertEqual(cli.wait(timeout=10), 130)


    def test_a_first_run_gets_its_time_left_from_the_progress_it_prints(self):
        # No earlier run of this kind: the time left comes from the pace of its own "n/m".
        j = self.d.submit(["sh", "-c", 'echo loading; sleep 0.5; for i in 1 2 3 4 5 6 7 8 9 10; do echo "step $i/10"; sleep 0.4; done'],
                          key="never-seen")

        def running():
            r = [x for x in self.d.get("/status")["running"] if x["id"] == j]
            return r[0] if r else None

        until(lambda: running() is not None)
        self.assertIsNone(running()["remaining"])  # loading, nothing to go by yet
        until(lambda: (running() or {}).get("remaining") is not None, timeout=5)
        left = running()["remaining"]
        self.assertGreater(left, 0.5)
        self.assertLess(left, 5.0)


class QuietDoorsTest(unittest.TestCase):
    def test_no_tcp_door_unless_asked_and_a_hung_gpu_reads_as_unmeasurable(self):
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            gpu = tmp / "gpu"
            os.mkfifo(gpu)  # reading it blocks forever, like a stuck nvidia-smi
            d = Daemon(tmp / "home", free_port(), gpu, tmp / "lock")
            env = d.env(KAWARIBANKO_STALE="1")
            del env["KAWARIBANKO_TCP"]
            proc = subprocess.Popen([KWB, "daemon"], env=env,
                                    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
            try:
                kwb = lambda *a: subprocess.run([KWB, *a], env=env,
                                                capture_output=True, text=True, timeout=10)
                until(lambda: (tmp / "home" / "sock").exists())
                time.sleep(1.5)
                out = kwb("status", "--json")
                self.assertEqual(out.returncode, 0, out.stderr)
                self.assertEqual(json.loads(out.stdout)["gpu"]["state"], "unmeasurable")
                with socket.socket() as s:
                    self.assertNotEqual(s.connect_ex(("127.0.0.1", d.port)), 0)
            finally:
                proc.kill()
                proc.wait()


class StartingTest(unittest.TestCase):
    def test_a_relative_home_starts_one_daemon_where_the_cli_looks(self):
        with tempfile.TemporaryDirectory() as tmp:
            gpu = Path(tmp) / "gpu"
            gpu.write_text("0,500,24564")
            # The started daemon does not inherit KAWARIBANKO_LOCK (a test switch), so its lock goes
            # under HOME: a HOME of its own keeps it off a real daemon's lock on this machine.
            env = dict(os.environ, KAWARIBANKO_HOME="./state", KAWARIBANKO_LOCK=str(Path(tmp) / "lock"),
                       HOME=str(Path(tmp) / "home"))
            out = subprocess.run([KWB, "status", "--json"], cwd=tmp, env=env, capture_output=True, text=True,
                                 timeout=15)
            try:
                self.assertEqual(out.returncode, 0, out.stderr)
                self.assertTrue((Path(tmp) / "state" / "sock").exists())
                self.assertFalse((Path(tmp) / "state" / "state").exists())
            finally:
                for line in subprocess.run(["pgrep", "-x", "kwb"], capture_output=True, text=True).stdout.split():
                    try:
                        if Path(f"/proc/{line}/cwd").resolve() == (Path(tmp) / "state").resolve():
                            os.kill(int(line), 9)  # only the daemon this test started
                    except OSError:
                        pass

    def test_a_bad_tick_stops_the_start(self):
        with tempfile.TemporaryDirectory() as tmp:
            env = dict(os.environ, KAWARIBANKO_HOME=str(Path(tmp) / "home"), KAWARIBANKO_LOCK=str(Path(tmp) / "lock"),
                       KAWARIBANKO_TICK="nan")
            out = subprocess.run([KWB, "daemon"], env=env, capture_output=True, text=True, timeout=10)
            self.assertNotEqual(out.returncode, 0)
            self.assertIn("out of range", out.stderr)


class MigrationTest(unittest.TestCase):
    def test_a_database_from_before_tokens_still_runs_its_queue(self):
        import sqlite3
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            home = tmp / "home"
            home.mkdir(mode=0o700)
            db = sqlite3.connect(home / "kawaribanko.db")
            db.execute("CREATE TABLE jobs (id INTEGER PRIMARY KEY AUTOINCREMENT, label TEXT, key TEXT,"
                       " cmd TEXT NOT NULL, cwd TEXT NOT NULL, env TEXT NOT NULL, light INTEGER NOT NULL DEFAULT 0,"
                       " after INTEGER, eta_declared REAL, state TEXT NOT NULL, submitted_at REAL NOT NULL,"
                       " started_at REAL, ended_at REAL, exit_code INTEGER, pid INTEGER)")
            db.execute("INSERT INTO jobs(cmd, cwd, env, eta_declared, state, submitted_at) VALUES(?,?,?,?,?,?)",
                       ('["true"]', "/tmp", json.dumps({"PATH": os.environ["PATH"]}), float("inf"), "queued", 1.0))
            db.commit()
            db.close()
            gpu = tmp / "gpu"
            gpu.write_text("0,500,24564")
            d = Daemon(home, free_port(), gpu, tmp / "lock")
            d.start()
            try:
                until(lambda: d.get("/jobs/1")["state"] == "done")
            finally:
                d.kill()
            db = sqlite3.connect(home / "kawaribanko.db")
            self.assertEqual(db.execute("SELECT env FROM jobs WHERE id=1").fetchone()[0], "{}")
            db.close()


class FakeComfy:
    """Enough of ComfyUI's HTTP API: a prompt is queued, runs for `polls` history reads, then
    finishes. `/free` lowers the fake GPU's VRAM, as unloading models would."""
    def __init__(self, gpu: Path, polls=2, lose_answer=False, ok=True, version="0.48.0"):
        import threading
        from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
        self.calls, self.queue, self.history, self.gpu = [], [], {}, gpu
        self.polls, self.lose_answer, self.ok, self.others = polls, lose_answer, ok, []
        # ComfyUI stops only the given prompt_id from 0.3.57; before, whatever runs.
        self.version, self.on_free = version, None
        fake = self

        class H(BaseHTTPRequestHandler):
            def log_message(self, *a):
                pass

            def reply(self, obj):
                data = json.dumps(obj).encode()
                self.send_response(200)
                self.send_header("Content-Type", "application/json")
                self.send_header("Content-Length", str(len(data)))
                self.end_headers()
                self.wfile.write(data)

            def do_GET(self):
                fake.calls.append(("GET", self.path, None))
                if self.path == "/system_stats":
                    return self.reply({"system": {"comfyui_version": fake.version}})
                if self.path == "/queue":
                    run = [[0, p["id"], {}, p["extra"], []] for p in fake.queue[:1]]
                    pend = [[0, p["id"], {}, p["extra"], []] for p in fake.queue[1:]] + fake.others
                    return self.reply({"queue_running": run, "queue_pending": pend})
                if self.path.startswith("/history"):
                    for p in list(fake.queue):
                        p["left"] -= 1
                        if p["left"] <= 0:
                            fake.queue.remove(p)
                            fake.history[p["id"]] = {
                                "prompt": [0, p["id"], {}, p["extra"], []],
                                "status": {"status_str": "success" if fake.ok else "error", "completed": fake.ok,
                                           "messages": [] if fake.ok else [["execution_error", {
                                               "node_id": "4", "node_type": "Loader", "exception_message": "boom"}]]},
                                "outputs": {"9": {"images": [{"filename": "a.png", "subfolder": "", "type": "output"}]}}}
                    if self.path == "/history" or self.path.startswith("/history?"):
                        return self.reply(fake.history)
                    pid = self.path.split("/")[2]
                    return self.reply({pid: fake.history[pid]} if pid in fake.history else {})
                self.reply({})

            def do_POST(self):
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])) or b"{}")
                fake.calls.append(("POST", self.path, body))
                if self.path == "/prompt":
                    pid = f"p{len(fake.history) + len(fake.queue) + 1}"
                    fake.queue.append({"id": pid, "extra": body.get("extra_data", {}), "left": fake.polls})
                    if fake.lose_answer:
                        self.close_connection = True
                        self.connection.shutdown(socket.SHUT_RDWR)
                        return
                    return self.reply({"prompt_id": pid, "number": 0, "node_errors": {}})
                if self.path == "/queue":
                    fake.queue = [p for p in fake.queue if p["id"] not in body.get("delete", [])]
                if self.path == "/interrupt" and fake.queue:
                    targeted = tuple(map(int, fake.version.split("."))) >= (0, 3, 57)
                    if not targeted or body.get("prompt_id") == fake.queue[0]["id"]:
                        fake.queue.pop(0)
                if self.path == "/free":
                    if fake.on_free:
                        fake.on_free()
                    else:
                        fake.gpu.write_text("0,500,24564")
                self.reply({})

        self.server = ThreadingHTTPServer(("127.0.0.1", 0), H)
        self.port = self.server.server_address[1]
        threading.Thread(target=self.server.serve_forever, daemon=True).start()

    def close(self):
        self.server.shutdown()
        self.server.server_close()

    def posts(self, path):
        return [c for c in self.calls if c[0] == "POST" and c[1] == path]

    def finish(self, pid):
        """The prompt ends on its own, as if its last step were done."""
        self.queue = [p for p in self.queue if p["id"] != pid]


class ComfyTest(unittest.TestCase):
    """`kwb comfy`: one generation, sent once, watched until it is over. The models stay loaded
    until a job that does not go through that ComfyUI is about to start."""
    tearDown, state, kwb = DaemonTest.tearDown, DaemonTest.state, DaemonTest.kwb

    def setUp(self):
        DaemonTest.setUp(self)
        self.wf = Path(self.tmp.name) / "立ち絵.json"
        self.wf.write_text(json.dumps({"3": {"class_type": "KSampler", "inputs": {}}}))

    def comfy(self, fake, *args, timeout=30):
        return self.kwb("comfy", str(self.wf), "--port", str(fake.port), *args, timeout=timeout)

    def test_a_generation_is_one_job_and_the_models_stay_loaded(self):
        self.gpu.write_text("0,9000,24564")
        fake = FakeComfy(self.gpu)
        try:
            out = self.comfy(fake)
            self.assertEqual(out.returncode, 0, out.stderr)
            sent = fake.posts("/prompt")
            self.assertEqual(len(sent), 1)
            mark = sent[0][2]["extra_data"]["kawaribanko"]
            self.assertTrue(mark.startswith("kawaribanko-"))
            self.assertEqual(fake.posts("/free"), [])
            job = self.d.get("/status")["recent"][0]
            self.assertEqual(job["label"], "ComfyUI 立ち絵")
            log = (self.d.home / "logs" / f"{job['id']}.log").read_text()
            self.assertIn(mark, log.split("prompt_id")[0])  # the mark is written before the send
            self.assertIn("output/a.png", log)
            self.assertIn(f"ComfyUI 127.0.0.1:{fake.port}", self.d.get("/holders"))
        finally:
            fake.close()

    def test_a_failed_generation_fails_the_job_with_the_reason(self):
        fake = FakeComfy(self.gpu, ok=False)
        try:
            out = self.comfy(fake)
            self.assertEqual(out.returncode, 1)
            job = self.d.get("/status")["recent"][0]
            self.assertIn("Loader (4): boom", (self.d.home / "logs" / f"{job['id']}.log").read_text())
        finally:
            fake.close()

    def test_a_workflow_saved_for_the_screen_is_not_sent(self):
        self.wf.write_text(json.dumps({"nodes": [], "links": []}))
        fake = FakeComfy(self.gpu)
        try:
            self.assertEqual(self.comfy(fake).returncode, 1)
            self.assertEqual(fake.posts("/prompt"), [])
        finally:
            fake.close()

    def run_after(self, fake):
        """A generation, then a job that does not go through ComfyUI. Returns the job's log."""
        self.assertEqual(self.comfy(fake).returncode, 0)
        out = self.kwb("run", "--", "echo", "the render")
        self.assertEqual(out.returncode, 0, out.stderr)
        job = self.d.get("/status")["recent"][0]
        return (self.d.home / "logs" / f"{job['id']}.log").read_text()

    def test_the_models_go_down_before_a_job_that_does_not_use_them(self):
        self.gpu.write_text("0,9000,24564")
        fake = FakeComfy(self.gpu)
        try:
            log = self.run_after(fake)
            self.assertEqual(len(fake.posts("/free")), 1)
            self.assertLess(log.index("モデルを下ろした"), log.index("the render"))
        finally:
            fake.close()

    def test_a_comfy_with_nothing_loaded_is_not_waited_for(self):
        self.gpu.write_text("0,500,24564")
        fake = FakeComfy(self.gpu)
        fake.on_free = lambda: None  # nothing to let go: VRAM stays where it is
        try:
            began_comfy = time.monotonic()
            self.assertEqual(self.comfy(fake).returncode, 0)
            began = time.monotonic()
            out = self.kwb("run", "--", "echo", "the render")
            self.assertEqual(out.returncode, 0, out.stderr)
            self.assertLess(time.monotonic() - began, 8, began - began_comfy)
        finally:
            fake.close()

    def test_the_next_generation_on_the_same_comfy_keeps_the_models(self):
        fake = FakeComfy(self.gpu)
        try:
            self.assertEqual(self.comfy(fake).returncode, 0)
            self.assertEqual(self.comfy(fake).returncode, 0)
            self.assertEqual(fake.posts("/free"), [])
        finally:
            fake.close()

    def test_models_stay_loaded_while_someone_else_waits_on_the_port(self):
        fake = FakeComfy(self.gpu)
        try:
            self.assertEqual(self.comfy(fake).returncode, 0)
            fake.others = [[5, "theirs", {}, {}, []]]
            out = self.kwb("run", "--", "true")
            self.assertEqual(out.returncode, 0, out.stderr)
            self.assertEqual(fake.posts("/free"), [])
        finally:
            fake.close()

    def test_a_lost_answer_is_found_by_its_mark_and_never_sent_twice(self):
        fake = FakeComfy(self.gpu, lose_answer=True)
        try:
            out = self.comfy(fake)
            self.assertEqual(out.returncode, 0, out.stderr)
            self.assertEqual(len(fake.posts("/prompt")), 1)
        finally:
            fake.close()

    def test_cancelling_takes_only_this_prompt_out_of_the_comfy_queue(self):
        fake = FakeComfy(self.gpu, polls=10_000)
        fake.queue.append({"id": "theirs", "extra": {}, "left": 10_000})  # running ahead of ours
        try:
            out = self.kwb("comfy", str(self.wf), "--port", str(fake.port), "--detach")
            job = int(out.stdout.strip())
            until(lambda: len(fake.posts("/prompt")) == 1)
            time.sleep(1)
            self.d.post(f"/jobs/{job}/cancel", {})
            until(lambda: self.state(job) == "cancelled")
            self.assertEqual(fake.posts("/queue")[0][2], {"delete": ["p2"]})
            self.assertEqual(fake.posts("/interrupt"), [])
            self.assertEqual([p["id"] for p in fake.queue], ["theirs"])
        finally:
            fake.close()

    def start_and_cancel_running(self, fake):
        out = self.kwb("comfy", str(self.wf), "--port", str(fake.port), "--detach")
        job = int(out.stdout.strip())
        until(lambda: len(fake.posts("/prompt")) == 1)
        time.sleep(1)
        self.d.post(f"/jobs/{job}/cancel", {})
        return job

    def test_a_recent_comfy_is_told_which_prompt_to_stop(self):
        fake = FakeComfy(self.gpu, polls=10_000)
        try:
            job = self.start_and_cancel_running(fake)
            until(lambda: self.state(job) == "cancelled", timeout=30)  # the models go down after
            self.assertEqual(fake.posts("/interrupt")[0][2], {"prompt_id": "p1"})
        finally:
            fake.close()

    def test_an_old_comfy_is_not_interrupted_ours_runs_to_its_end(self):
        # An old ComfyUI stops whatever runs; ours could end just before and theirs be stopped.
        fake = FakeComfy(self.gpu, polls=10_000, version="0.3.40")
        try:
            job = self.start_and_cancel_running(fake)
            time.sleep(2)
            self.assertEqual(self.state(job), "running")
            fake.finish("p1")
            until(lambda: self.state(job) == "cancelled", timeout=30)
            self.assertEqual(fake.posts("/interrupt"), [])
            log = (self.d.home / "logs" / f"{job}.log").read_text()
            self.assertIn("終わるまで待つ", log)
        finally:
            fake.close()

    def test_a_generation_queued_right_after_free_is_not_waited_for(self):
        fake = FakeComfy(self.gpu)
        fake.on_free = lambda: fake.others.append([7, "theirs", {}, {}, []])
        try:
            began = time.monotonic()
            log = self.run_after(fake)
            self.assertLess(time.monotonic() - began, 15)
            self.assertIn("ほかの生成が来た", log)
        finally:
            fake.close()

    def test_a_comfy_that_is_gone_does_not_stop_the_next_job(self):
        fake = FakeComfy(self.gpu)
        self.assertEqual(self.comfy(fake).returncode, 0)
        fake.close()
        out = self.kwb("run", "--", "echo", "still runs")
        self.assertEqual(out.returncode, 0, out.stderr)


class HolderTest(unittest.TestCase):
    """`kwb holder`: anything that keeps the GPU loaded is let go before a job that does not use it."""
    tearDown, kwb = DaemonTest.tearDown, DaemonTest.kwb

    def setUp(self):
        DaemonTest.setUp(self)
        self.mark = Path(self.tmp.name) / "released"
        out = self.kwb("holder", "models", "--", "sh", "-c", f"echo let go >> {self.mark}")
        self.assertEqual(out.returncode, 0, out.stderr)

    def released(self):
        return self.mark.read_text().count("let go") if self.mark.exists() else 0

    def test_a_job_lets_the_holders_go_first(self):
        out = self.kwb("run", "--", "sh", "-c", f"cat {self.mark}")
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertIn("let go", out.stdout)  # done before the command, which read it
        self.assertIn("models を下ろす", out.stdout)

    def test_a_job_that_uses_the_holder_keeps_it(self):
        self.assertEqual(self.kwb("run", "--uses", "models", "--", "true").returncode, 0)
        self.assertEqual(self.released(), 0)

    def test_holders_are_listed_and_taken_away(self):
        self.assertIn("models\tsh -c", self.kwb("holder").stdout)
        self.assertEqual(self.kwb("holder", "models", "--remove").returncode, 0)
        self.assertEqual(self.kwb("run", "--", "true").returncode, 0)
        self.assertEqual(self.released(), 0)

    def test_a_release_that_fails_or_hangs_does_not_stop_the_job(self):
        self.kwb("holder", "models", "--", "false")
        out = self.kwb("run", "--", "echo", "ran")
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertIn("ran", out.stdout)

    def test_what_a_release_leaves_behind_does_not_hold_the_job(self):
        self.kwb("holder", "models", "--", "sh", "-c", "sleep 300 & exit 0")
        began = time.time()
        out = self.kwb("run", "--", "echo", "ran")
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertLess(time.time() - began, 20)

    def test_a_holder_a_running_light_job_uses_is_kept(self):
        first = self.d.submit(["sleep", "30"], light=True, uses="models")
        until(lambda: self.d.job(first)["state"] == "running")
        second = self.d.submit(["true"], light=True)
        until(lambda: self.d.job(second)["state"] == "done")
        self.assertEqual(self.released(), 0)

    def test_the_tcp_door_cannot_set_a_holder(self):
        r = self.d.call("POST", "/holders", {"name": "x", "release": ["true"]}, tcp=True)
        self.assertEqual(r, {"http_status": 403})


class StreamTest(unittest.TestCase):
    """The GPU read the way it is on the PC: one nvidia-smi left running, printing a line each
    tick (a fake one on PATH), not the file the other tests read whenever they like."""
    tearDown = DaemonTest.tearDown

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        tmp = Path(self.tmp.name)
        self.gpu = tmp / "gpu"
        self.gpu.write_text("0, 500, 24564, 10.0, 300.0\n")
        bin_dir = tmp / "bin"
        bin_dir.mkdir()
        smi = bin_dir / "nvidia-smi"
        smi.write_text('#!/bin/sh\nms=1000; prev=""\n'
                       'for a in "$@"; do [ "$prev" = "-lms" ] && ms=$a; prev=$a; done\n'
                       'while :; do cat "$FAKE_SMI_FILE"; sleep "$(awk "BEGIN{print $ms/1000}")"; done\n')
        smi.chmod(0o755)
        self.d = Daemon(tmp / "home", free_port(), self.gpu, tmp / "lock")
        base = self.d.env(KAWARIBANKO_TICK="0.2", FAKE_SMI_FILE=str(self.gpu),
                          PATH=f"{bin_dir}:{os.environ['PATH']}")
        base.pop("KAWARIBANKO_FAKE_GPU")
        self.d.env = lambda **extra: base | extra
        self.d.start()
        until(lambda: self.d.get("/status")["gpu"]["state"] == "free", timeout=20)

    def test_memory_a_job_leaves_held_is_told(self):
        for n in range(3):  # at different moments within a tick
            self.gpu.write_text("0, 500, 24564, 10.0, 300.0\n")
            time.sleep(0.5 + 0.07 * n)
            a = self.d.submit(["sh", "-c", f"sleep 0.6; {self.put('0, 16000, 24564, 10.0, 300.0')}; "
                                           f"sleep 0.{n + 1}"])
            until(lambda: self.d.job(a)["state"] == "done", timeout=20)
            self.assertGreaterEqual(self.d.job(a)["vram_left"] or 0, 15000, f"try {n}")

    def put(self, line):
        """A shell command that changes the reading at once: the fake nvidia-smi never reads a
        half-written file."""
        return f"echo '{line}' > {self.gpu}.new && mv {self.gpu}.new {self.gpu}"

    def test_memory_a_job_takes_at_once_and_leaves_held_is_told(self):
        a = self.d.submit(["sh", "-c", f"{self.put('0, 16000, 24564, 10.0, 300.0')}; sleep 0.5"])
        until(lambda: self.d.job(a)["state"] == "done", timeout=20)
        self.assertGreaterEqual(self.d.job(a)["vram_left"] or 0, 15000)

    def test_work_a_job_leaves_running_holds_the_next(self):
        a = self.d.submit(["sh", "-c", f"sleep 0.6; {self.put('90, 500, 24564, 200.0, 300.0')}"])
        b = self.d.submit(["true"])
        until(lambda: self.d.job(a)["state"] == "done", timeout=20)
        time.sleep(1.0)
        self.assertEqual(self.d.job(b)["state"], "queued")
        self.gpu.write_text("0, 500, 24564, 10.0, 300.0\n")
        until(lambda: self.d.job(b)["state"] == "done", timeout=30)


class LeftTest(unittest.TestCase):
    """A command that ends while what it started runs on: shown, and let go once the GPU is quiet."""
    tearDown, state = DaemonTest.tearDown, DaemonTest.state

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        tmp = Path(self.tmp.name)
        self.gpu = tmp / "gpu"
        self.gpu.write_text("0,500,24564")
        self.d = Daemon(tmp / "home", free_port(), self.gpu, tmp / "lock")
        env = self.d.env

        def with_quiet(**extra):
            return env(KAWARIBANKO_LEFT_QUIET="1.5", **extra)
        self.d.env = with_quiet
        self.d.start()
        until(lambda: self.d.get("/status")["gpu"]["state"] == "free")

    def tearDown(self):
        DaemonTest.tearDown(self)

    def leave(self, seconds):
        """A command that starts a process of its own in the background and ends at once."""
        return self.d.submit(["sh", "-c", f"sleep {seconds} & exit 3"])

    def test_it_is_shown_and_let_go_with_what_it_left_running(self):
        self.gpu.write_text("90,500,24564")  # busy: not let go yet
        a = self.leave(61.4826)
        b = self.d.submit(["true"])
        until(lambda: (self.d.get("/status")["running"] or [{}])[0].get("main_ended"))
        r = self.d.get("/status")["running"][0]
        self.assertEqual(r["id"], a)
        self.assertTrue(any("sleep 61.4826" in p for p in r["left"]), r["left"])
        self.assertTrue(any("sleep 61.4826" in p for p in self.d.job(a)["left"]))
        time.sleep(2.5)
        self.assertEqual(self.state(a), "running")  # the GPU is not quiet
        self.gpu.write_text("0,500,24564")
        until(lambda: self.state(a) == "failed", timeout=15)
        job = self.d.job(a)
        self.assertEqual(job["exit_code"], 3)  # the command's own
        self.assertIn("置いて順番を返した", job["reason"])
        self.assertLess(job["ended_at"] - job["started_at"], 2.0)  # timed to the command's end
        until(lambda: self.state(b) == "done")
        pid = int(next(p for p in r["left"] if "sleep 61.4826" in p).split()[0])
        self.assertIn("sleep 61.4826", job["reason"])
        os.kill(pid, 0)  # left running, not stopped
        os.kill(pid, 9)

    def test_a_command_that_failed_returns_to_its_caller_while_what_it_left_keeps_the_turn(self):
        # A spilled training: full utilization, little power (70 W of 450 W).
        self.gpu.write_text("100,22980,24564,70.5,450,1650,3135")
        out = DaemonTest.kwb(self, "run", "--wait-limit", "0", "--", "sh", "-c", "echo look; sleep 61.4827 & exit 3")
        self.assertEqual(out.returncode, 3, out.stderr)
        self.assertIn("look", out.stdout)
        self.assertIn("順番も持ったまま", out.stderr)
        a = self.d.get("/status")["running"][0]["id"]
        self.assertEqual(DaemonTest.kwb(self, "wait", str(a)).returncode, 3)
        b = self.d.submit(["true"])
        time.sleep(2.5)  # past LEFT_QUIET
        self.assertEqual((self.state(a), self.state(b)), ("running", "queued"))
        self.assertIsNone(self.d.job(a)["exit_code"])
        self.gpu.write_text("0,500,24564")
        until(lambda: self.state(b) == "done", timeout=15)
        self.assertEqual((self.state(a), self.d.job(a)["exit_code"]), ("failed", 3))
        os.kill(int(self.d.job(a)["reason"].split(" sleep 61.4827")[0].split()[-1]), 9)

    def test_a_failed_command_whose_helper_ends_moments_later_is_waited_for(self):
        out = DaemonTest.kwb(self, "run", "--", "sh", "-c", "(sleep 1; echo LASTLINE) & exit 1")
        self.assertEqual(out.returncode, 1, out.stderr)
        self.assertIn("LASTLINE", out.stdout)
        self.assertNotIn("順番も持ったまま", out.stderr)

    def test_a_training_left_outside_the_job_holds_the_next_one(self):
        # Its follower ended and left nothing marked: only the GPU shows that it goes on.
        self.gpu.write_text("100,22980,24564,70.5,450,1650,3135")
        a = self.d.submit(["sh", "-c", "exit 3"])
        b = self.d.submit(["true"])
        until(lambda: self.state(a) == "failed")
        time.sleep(1.5)
        self.assertEqual(self.state(b), "queued")
        self.gpu.write_text("0,500,24564")
        until(lambda: self.state(b) == "done")

    def test_a_command_that_ended_well_is_waited_for_with_what_it_left(self):
        out = DaemonTest.kwb(self, "run", "--", "sh", "-c", "(sleep 1; echo late) & exit 0")
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertIn("late", out.stdout)

    def test_what_works_on_the_cpu_keeps_the_turn(self):
        a = self.d.submit(["sh", "-c", "(while :; do :; done) & exit 0"])
        until(lambda: self.d.job(a)["main_ended"])
        time.sleep(4)
        self.assertEqual(self.state(a), "running")  # tearDown stops it

    def test_short_children_one_after_another_keep_the_turn(self):
        a = self.d.submit(["sh", "-c", "(while :; do timeout 0.4 sh -c 'while :; do :; done'; done) & exit 0"])
        until(lambda: self.d.job(a)["main_ended"])
        time.sleep(4)
        self.assertEqual(self.state(a), "running")  # tearDown stops it

    def test_a_command_that_ends_with_nothing_left_shows_nothing(self):
        a = self.d.submit(["sh", "-c", "sleep 0.5"])
        until(lambda: self.state(a) == "done")
        self.assertIsNone(self.d.job(a)["main_ended"])

class ServeTest(unittest.TestCase):
    """`kwb serve`: a server comes up in turn, gives the turn back once ready and is a holder."""
    tearDown, kwb = DaemonTest.tearDown, DaemonTest.kwb

    def setUp(self):
        DaemonTest.setUp(self)
        self.up = Path(self.tmp.name) / "up"

    def serve(self, name="tts", ready=None, cmd=("sleep", "300")):
        return self.d.submit(list(cmd), serve=name, ready=ready)

    def state(self, job_id):
        return self.d.job(job_id)["state"]

    def test_it_holds_the_turn_until_ready_and_is_let_go_before_another_job(self):
        s = self.serve(ready=f"test -f {self.up}")
        b = self.d.submit(["true"])
        until(lambda: self.state(s) == "running")
        time.sleep(0.6)
        self.assertEqual(self.state(b), "queued")  # still coming up
        self.up.touch()
        until(lambda: self.state(b) == "done", timeout=20)
        self.assertEqual(self.state(s), "done")  # stopped to make room: its normal end
        self.assertNotIn("tts", self.d.get("/holders"))
        self.assertIn("tts を下ろす", Path(self.d.job(b)["log"]).read_text())

    def test_a_job_through_it_keeps_it(self):
        s = self.serve()
        until(lambda: self.state(s) == "serving")
        self.assertIn("tts", self.d.get("/holders"))
        self.assertEqual([j["id"] for j in self.d.get("/status")["serving"]], [s])
        b = self.d.submit(["true"], uses="tts")
        until(lambda: self.state(b) == "done")
        self.assertEqual(self.state(s), "serving")

    def test_a_server_that_ends_is_no_longer_a_holder(self):
        s = self.serve(cmd=("sleep", "0.8"))
        until(lambda: self.state(s) == "serving")
        until(lambda: self.state(s) == "done")
        self.assertNotIn("tts", self.d.get("/holders"))

    def test_comfy_through_a_server_not_up_yet_drops_the_old_registration(self):
        self.kwb("holder", "ComfyUI 127.0.0.1:8188", "--", "true")
        self.d.submit(["sleep", "3"])
        self.serve(name="comfy", cmd=("true",))  # queued behind the job above; nothing left after
        wf = Path(self.tmp.name) / "wf.json"
        wf.write_text("{}")
        self.kwb("comfy", str(wf), "--port", "8188", "--uses", "comfy", "--detach")
        self.assertNotIn("ComfyUI 127.0.0.1:8188", self.d.get("/holders"))

    def test_comfy_through_a_name_not_a_server_keeps_the_registration(self):
        self.kwb("holder", "ComfyUI 127.0.0.1:8188", "--", "true")
        wf = Path(self.tmp.name) / "wf.json"
        wf.write_text("{}")
        self.kwb("comfy", str(wf), "--port", "8188", "--uses", "typo", "--detach")
        self.assertIn("ComfyUI 127.0.0.1:8188", self.d.get("/holders"))

    def test_one_server_per_name(self):
        self.serve()
        r = self.d.post("/jobs", dict(cmd=["sleep", "1"], cwd="/tmp", serve="tts"))
        self.assertEqual(r, {"http_status": 400})
        self.kwb("holder", "models", "--", "true")
        r = self.d.post("/jobs", dict(cmd=["sleep", "1"], cwd="/tmp", serve="models"))
        self.assertEqual(r, {"http_status": 400})  # not taken over from the one who registered it

    def test_a_server_a_script_puts_in_the_background_still_comes_up(self):
        s = self.serve(ready=f"test -f {self.up}", cmd=("sh", "-c", "sleep 300 & exit 0"))
        until(lambda: self.state(s) == "running")
        time.sleep(0.3)
        self.up.touch()
        until(lambda: self.state(s) == "serving")

    def test_what_comes_after_a_server_starts_once_it_is_up(self):
        s = self.serve()
        b = self.d.submit(["true"], uses="tts", after=s)
        until(lambda: self.state(b) == "done")
        self.assertEqual(self.state(s), "serving")

    def test_one_that_never_comes_up_has_failed_whatever_it_returned(self):
        s = self.serve(ready="false", cmd=("sh", "-c", "sleep 1 & exit 0"))
        b = self.d.submit(["true"], after=s)
        until(lambda: self.state(s) not in ("queued", "running"), timeout=20)
        self.assertEqual(self.state(s), "failed")
        self.assertIn("準備ができる前に終わった", self.d.job(s)["reason"])
        self.assertEqual(self.d.job(s)["exit_code"], 1)  # failed: not the 0 its script returned
        until(lambda: self.state(b) != "queued")
        self.assertNotEqual(self.state(b), "done")

    def test_a_check_that_passes_after_the_server_failed_does_not_make_it_ready(self):
        # Another server on the port would answer; this one has already failed.
        s = self.serve(ready="sleep 0.5", cmd=("false",))
        until(lambda: self.state(s) not in ("queued", "running"), timeout=20)
        self.assertEqual(self.state(s), "failed")
        self.assertIn("準備ができる前に終わった", self.d.job(s)["reason"])

    def test_a_command_that_fails_leaving_a_server_behind_has_it_stopped(self):
        s = self.serve(ready="false", cmd=("sh", "-c", "sleep 300 & exit 1"))
        until(lambda: self.state(s) not in ("queued", "running"), timeout=10)
        self.assertEqual(self.state(s), "failed")

    def test_a_server_let_go_ended_well(self):
        s = self.serve()
        until(lambda: self.state(s) == "serving")
        b = self.d.submit(["true"])
        until(lambda: self.state(b) == "done", timeout=20)
        self.assertEqual((self.state(s), self.d.job(s)["exit_code"]), ("done", 0))

    def test_its_name_cannot_be_changed_or_taken_away_as_a_holder(self):
        s = self.serve()
        until(lambda: self.state(s) == "serving")
        for release in (None, ["true"]):
            r = self.d.post("/holders", {"name": "tts", "release": release})
            self.assertEqual(r.get("http_status"), 400, r)
        self.assertIn("__unserve", self.d.get("/holders")["tts"])

    def test_one_stopped_while_coming_up_is_cancelled_not_served(self):
        s = self.serve(ready=f"test -f {self.up}")
        until(lambda: self.state(s) == "running")
        self.d.post(f"/jobs/{s}/cancel")
        until(lambda: self.state(s) == "cancelled")
        self.assertNotIn("tts", self.d.get("/holders"))

    def test_the_next_one_is_estimated_by_the_time_to_come_up(self):
        s = self.serve()
        until(lambda: self.state(s) == "serving")
        time.sleep(2)
        self.d.post(f"/jobs/{s}/cancel")
        until(lambda: self.state(s) == "done")
        self.d.post("/hold")
        self.serve()
        estimate = self.d.get("/status")["queue"][0]["estimate"]
        self.assertEqual(estimate["source"], "history")
        self.assertLess(estimate["seconds"], 1.5)

    def test_the_command_returns_once_it_is_up(self):
        cli = subprocess.Popen([KWB, "serve", "tts", "--ready", f"test -f {self.up}", "--", "sleep", "300"],
                               env=self.d.env(), stdin=subprocess.DEVNULL, stdout=subprocess.PIPE,
                               stderr=subprocess.PIPE, text=True)
        time.sleep(1.0)
        self.assertIsNone(cli.poll())
        self.up.touch()
        out, err = cli.communicate(timeout=15)
        self.assertEqual(cli.returncode, 0, err)
        self.assertIn("tts が起きた", err)


def windows_processes(marker, name="PING.EXE"):
    """Windows processes called `name` whose command line holds `marker`, through PowerShell."""
    ps = "/mnt/c/Windows/System32/WindowsPowerShell/v1.0/powershell.exe"
    out = subprocess.run([ps, "-NoProfile", "-Command",
                          f"@(Get-CimInstance Win32_Process | Where-Object {{ $_.CommandLine -like '*{marker}*' "
                          f"-and $_.Name -eq '{name}' }}).Count"],
                         capture_output=True, text=True, timeout=60, cwd="/mnt/c")
    if out.returncode != 0 or not out.stdout.strip():
        raise AssertionError(f"could not list Windows processes: {out.stderr}")
    return int(out.stdout.strip())


class HookTest(unittest.TestCase):
    """`kwb agents hook`: Claude Code's PreToolUse hook turns away GPU work sent around the window."""
    tearDown, kwb = DaemonTest.tearDown, DaemonTest.kwb

    def setUp(self):
        DaemonTest.setUp(self)

    def hook(self, command, tool="Bash", rules=None):
        env = self.d.env()
        if rules is not None:
            path = Path(self.d.home) / "hook.toml"
            path.write_text(rules)
            env["KAWARIBANKO_HOOK_RULES"] = str(path)
        out = subprocess.run([KWB, "agents", "hook"], env=env, capture_output=True, text=True, timeout=10,
                             input=json.dumps({"tool_name": tool, "tool_input": {"command": command}}))
        self.assertEqual(out.returncode, 0, out.stderr)
        return json.loads(out.stdout)["hookSpecificOutput"] if out.stdout.strip() else None

    def test_gpu_work_around_the_window_is_denied_with_the_way_through(self):
        said = self.hook("blender -b scene.blend -f 1")
        self.assertEqual(said["hookEventName"], "PreToolUse")
        self.assertEqual(said["permissionDecision"], "deny")
        self.assertIn("kwb run", said["permissionDecisionReason"])

    def test_work_through_the_window_and_other_tools_pass(self):
        self.assertIsNone(self.hook("kwb run --label r -- blender -b scene.blend -f 1"))
        self.assertIsNone(self.hook("ls -la"))
        self.assertIsNone(self.hook("blender -b a.blend -f 1", tool="Write"))

    def test_input_it_cannot_read_passes(self):
        out = subprocess.run([KWB, "agents", "hook"], env=self.d.env(), capture_output=True, text=True, timeout=10,
                             input="not json")
        self.assertEqual((out.returncode, out.stdout), (0, ""))

    def test_a_stopped_window_gets_in_nobodys_way(self):
        self.d.kill()
        self.d.proc.wait()
        self.assertIsNone(self.hook("python train.py"))

    def test_antigravity_gets_its_own_shape_of_answer(self):
        def ask(command):
            out = subprocess.run([KWB, "agents", "hook"], env=self.d.env(), capture_output=True, text=True, timeout=10,
                                 input=json.dumps({"toolCall": {"id": "t", "name": "run_command",
                                                                "args": {"CommandLine": command}}}))
            self.assertEqual(out.returncode, 0, out.stderr)
            return json.loads(out.stdout)
        refused = ask("blender -b a.blend -f 1")
        self.assertEqual(refused["decision"], "deny")
        self.assertIn("kwb run", refused["reason"])
        self.assertEqual(ask("ls -la"), {})

    def test_the_old_name_kwb_hook_still_works(self):
        out = subprocess.run([KWB, "hook"], env=self.d.env(), capture_output=True, text=True, timeout=10,
                             input=json.dumps({"tool_name": "Bash", "tool_input": {"command": "blender -b a.blend -f 1"}}))
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertIn('"deny"', out.stdout)

    def test_the_owners_rules_add_to_the_ones_that_come_with_it(self):
        mine = '[[rule]]\nwhat = "upscale"\nprograms = ["realesrgan"]\nflags = ["-i"]\n'
        self.assertIn("upscale", self.hook("realesrgan -i a.png -o b.png", rules=mine)["permissionDecisionReason"])
        self.assertIsNone(self.hook("realesrgan --list", rules=mine))
        self.assertIsNotNone(self.hook("blender -b a.blend -f 1", rules=mine))
        only = "replace_defaults = true\n" + mine
        self.assertIsNone(self.hook("blender -b a.blend -f 1", rules=only))

    def test_a_broken_rules_file_keeps_the_ones_that_come_with_it_and_says_so(self):
        self.assertIsNotNone(self.hook("blender -b a.blend -f 1", rules="[[rule]\nnonsense"))
        env = self.d.env()
        env["KAWARIBANKO_HOOK_RULES"] = str(Path(self.d.home) / "hook.toml")
        out = subprocess.run([KWB, "agents", "rules"], env=env, capture_output=True, text=True, timeout=10)
        self.assertEqual(out.returncode, 1)
        self.assertIn("hook.toml", out.stdout)
        self.assertIn("blender", out.stdout)


class EnglishTest(unittest.TestCase):
    """Outside a Japanese locale, kwb speaks English, in the CLI and in the job's log."""
    tearDown = DaemonTest.tearDown

    def setUp(self):
        DaemonTest.setUp(self)

    def kwb(self, *args):
        env = dict(self.d.env(), KAWARIBANKO_LANG="en")
        return subprocess.run([KWB, *args], env=env, capture_output=True, text=True, timeout=15)

    def test_the_cli_and_the_log_speak_english(self):
        self.assertIn("Wait for the turn", self.kwb("--help").stdout)
        self.kwb("holder", "models", "--", "true")
        out = self.kwb("run", "--", "echo", "hi")
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertIn("queued #1", out.stderr)
        log = Path(self.d.job(1)["log"]).read_text()
        self.assertIn("letting go models", log)
        self.assertIn("#1 succeeded, exit code 0", self.kwb("show", "1").stdout)


class SetupTest(unittest.TestCase):
    """`kwb setup` and `kwb doctor`, with the integrations' own setup and doctor."""
    tearDown = DaemonTest.tearDown

    def setUp(self):
        DaemonTest.setUp(self)
        self.config = Path(tempfile.mkdtemp())
        self.addCleanup(shutil.rmtree, self.config, True)

    def kwb(self, *args):
        # A HOME of its own: setup finds Codex and Antigravity by their folders there.
        env = dict(self.d.env(), HOME=str(self.config / "home"), XDG_CONFIG_HOME=str(self.config),
                   CLAUDE_CONFIG_DIR=str(self.config / "claude"))
        env.pop("KAWARIBANKO_LANG")
        return subprocess.run([KWB, *args], env=env, capture_output=True, text=True, timeout=30)

    def test_setup_writes_the_language_and_sets_up_claude_code(self):
        out = self.kwb("setup", "--yes", "--lang", "en")
        self.assertIn('lang = "en"', (self.config / "kawaribanko" / "config.toml").read_text())
        settings = json.loads((self.config / "claude" / "settings.json").read_text())
        hook = settings["hooks"]["PreToolUse"][0]["hooks"][0]["command"]
        self.assertIn("kwb-agents", hook)
        self.assertIn("kwb-agents", settings["statusLine"]["command"])
        self.assertIn("✓", out.stdout)
        doctor = self.kwb("doctor")
        self.assertIn("✓ Claude Code's hook", doctor.stdout)
        again = self.kwb("setup", "--yes")
        self.assertIn("set up already", again.stdout)

    def test_the_language_chosen_in_setup_is_spoken_by_setup_itself(self):
        # LANG=C says English; --lang ja must win for the rest of this same run, kwb's own lines too.
        env = dict(self.d.env(), HOME=str(self.config / "home"), XDG_CONFIG_HOME=str(self.config),
                   CLAUDE_CONFIG_DIR=str(self.config / "claude"), LANG="C", LC_ALL="", LC_MESSAGES="")
        env.pop("KAWARIBANKO_LANG")
        out = subprocess.run([KWB, "setup", "--yes", "--lang", "ja"], env=env, capture_output=True,
                             text=True, timeout=30)
        self.assertIn("窓口", out.stdout)
        self.assertNotIn("the queue", out.stdout)

    def test_setup_puts_the_hook_in_codex_and_antigravity_when_they_are_there(self):
        home = self.config / "home"
        (home / ".codex").mkdir(parents=True)
        (home / ".gemini" / "antigravity-cli").mkdir(parents=True)
        out = self.kwb("setup", "--yes", "--lang", "en")
        codex = json.loads((home / ".codex" / "hooks.json").read_text())
        self.assertIn("kwb-agents", codex["hooks"]["PreToolUse"][0]["hooks"][0]["command"])
        self.assertIn("/hooks", out.stdout)
        agy = json.loads((home / ".gemini" / "config" / "hooks.json").read_text())
        self.assertEqual(agy["kawaribanko"]["PreToolUse"][0]["matcher"], "run_command")
        self.assertIn("✓ Antigravity's hook", self.kwb("doctor").stdout)

    def test_an_old_comfy_registration_is_fixed(self):
        self.kwb("holder", "ComfyUI 127.0.0.1:8188", "--", "/old/kwb", "__comfy-free", "--host", "127.0.0.1",
                 "--port", "8188")
        self.assertNotEqual(self.kwb("comfy", "doctor").returncode, 0)
        self.assertEqual(self.kwb("comfy", "setup", "--yes").returncode, 0)
        release = self.kwb("holder", "ComfyUI 127.0.0.1:8188").stdout.split()
        self.assertTrue(release[0].endswith("kwb-comfy"), release)
        self.assertEqual(release[1:], ["__free", "--host", "127.0.0.1", "--port", "8188"])


class IntegrationTest(unittest.TestCase):
    """`kwb NAME` runs the program kwb-NAME, as git does."""

    def test_an_unknown_name_is_said_with_the_program_looked_for(self):
        out = subprocess.run([KWB, "nosuch", "x"], capture_output=True, text=True, timeout=10)
        self.assertEqual(out.returncode, 2)
        self.assertIn("kwb-nosuch", out.stderr)

    def test_the_integration_is_told_which_kwb_called_it(self):
        with tempfile.TemporaryDirectory() as tmp:
            tool = Path(tmp) / "kwb-echo"
            tool.write_text('#!/bin/sh\necho "$KWB" "$@"\n')
            tool.chmod(0o755)
            env = dict(os.environ, PATH=f"{tmp}:{os.environ['PATH']}")
            out = subprocess.run([KWB, "echo", "a", "b"], env=env, capture_output=True, text=True, timeout=10)
        self.assertEqual(out.returncode, 0, out.stderr)
        self.assertEqual(out.stdout.split(), [str(Path(KWB).resolve()), "a", "b"])


@unittest.skipUnless(shutil.which("kwb-winrun.exe") and os.path.exists("/mnt/c/Windows/System32/cmd.exe"),
                     "needs WSL with kwb-winrun.exe on the PATH")
class WindowsTest(unittest.TestCase):
    """A Windows program runs through kwb-winrun.exe: its own children are waited for, and
    cancelling stops all of them."""
    tearDown, state = DaemonTest.tearDown, DaemonTest.state

    def setUp(self):
        DaemonTest.setUp(self)

    def submit(self, line):
        return self.d.post("/jobs", dict(cmd=["cmd.exe", "/c", line], cwd="/mnt/c",
                                         env={"PATH": os.environ["PATH"]}))["id"]

    def test_the_turn_waits_for_what_the_windows_program_started(self):
        a = self.submit("start /b ping -n 3 127.0.0.61 >nul & exit /b 3")
        until(lambda: self.state(a) == "failed", timeout=30)
        j = self.d.job(a)
        self.assertEqual(j["exit_code"], 3)
        self.assertGreater(j["ended_at"] - j["started_at"], 1.5)  # ping ran on after cmd ended

    def test_cancelling_stops_the_windows_program_and_its_children(self):
        a = self.submit("ping -n 120 127.0.0.62 >nul")
        until(lambda: windows_processes("127.0.0.62") >= 1, timeout=30)
        self.d.post(f"/jobs/{a}/cancel", {})
        until(lambda: self.state(a) == "cancelled", timeout=30)
        until(lambda: windows_processes("127.0.0.62") == 0, timeout=30)


if __name__ == "__main__":
    unittest.main()

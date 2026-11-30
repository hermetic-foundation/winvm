#!/usr/bin/env python3
"""Exercise the job CLI on Linux with fake media, QEMU, and TPM tools."""

import base64
import hashlib
import io
import json
import os
from pathlib import Path
import signal
import socket
import stat
import subprocess
import sys
import tempfile
import threading
import time
import unittest

TOOLS = ("prepare-media", "qemu-img", "swtpm", "qemu")
WORKSPACE_ROOT = r"C:\Temp\job"


def proc_start_time(pid):
    try:
        fields = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
    except (FileNotFoundError, ProcessLookupError):
        return None
    return fields[19]


def record(event, **data):
    payload = {"event": event, "pid": os.getpid(), **data}
    with open(os.environ["WINVM_TEST_EVENTS"], "ab", buffering=0) as events:
        events.write(json.dumps(payload).encode() + b"\n")


def prepare_media(scenario):
    staging, password = Path(sys.argv[2]), Path(sys.argv[4])
    secret = password.read_text().strip()
    record(
        "prepare",
        state=str(staging.parent),
        state_mode=stat.S_IMODE(staging.parent.stat().st_mode),
        password_mode=stat.S_IMODE(password.stat().st_mode),
        password_digest=hashlib.sha256(secret.encode()).hexdigest(),
        password_ok=(
            len(secret) >= 20
            and secret.isascii()
            and any(c.isupper() for c in secret)
            and any(c.islower() for c in secret)
            and any(c.isdigit() for c in secret)
        ),
    )
    if scenario == "setup-failed":
        sys.exit(12)
    if scenario == "large-exit":
        print("installer diagnostics", flush=True)
    if scenario == "prepare-timeout":
        child = subprocess.Popen([sys.executable, "-c", "import time; time.sleep(60)"])
        record("descendant", pid=child.pid, started=proc_start_time(child.pid))
        child.wait()
    if scenario == "combined-timeout":
        time.sleep(3)
    if gate := os.environ.get("WINVM_TEST_GATE"):
        while not Path(gate).exists():
            time.sleep(0.01)
    for name in ("setup.iso", "answer.iso"):
        (staging / name).touch()


def listen(name):
    server = socket.socket(socket.AF_UNIX)
    server.bind(name)
    server.listen()
    return server


def send_json(stream, response):
    stream.write(json.dumps(response).encode() + b"\n")


def workspace_command(args, files, exit_code):
    script = base64.b64decode(args[-1]).decode("utf-16-le")
    operation = base64.b64decode(script.splitlines()[0].split("'")[1]).decode()
    result = {"exited": True, "exitcode": 0}
    if operation == "init":
        encoded_path = base64.b64encode(WORKSPACE_ROOT.encode())
        result["out-data"] = base64.b64encode(encoded_path).decode()
    elif operation == "run":
        request = json.loads(files[rf"{WORKSPACE_ROOT}\request.json"])
        assert request["program"] == "job.exe"
        source = files[rf"{WORKSPACE_ROOT}\workspace\inputs\fixture.dat"]
        files[rf"{WORKSPACE_ROOT}\workspace\-reports\test result.log"] = b"report: " + source
        result.update({
            "exitcode": exit_code,
            "out-data": base64.b64encode(b"guest output\n").decode(),
            "err-data": base64.b64encode(b"guest diagnostics\n").decode(),
        })
    else:
        assert operation in {"prepare", "check", "remove"}
    return result


def qemu(scenario):
    running = threading.Event()
    workspace_files = {}
    workspace_exit_code = {"workspace-artifact": 23, "workspace-success": 0}.get(scenario)

    def monitor(stream):
        send_json(stream, {"QMP": {}})
        for line in stream:
            request = json.loads(line)
            command = request["execute"]
            if command == "quit":
                os._exit(0)
            if command == "cont":
                running.set()
            value = {
                "query-kvm": {"enabled": True},
                "query-status": {"running": running.is_set()},
                "query-named-block-nodes": [],
            }.get(command, {})
            send_json(stream, {"return": value, "id": request["id"]})

    def agent(stream):
        prefix = stream.read(1)
        if not prefix:
            return
        assert prefix == b"\xff"
        pending_command = False
        workspace_status = None
        open_file = None
        for line in stream:
            request = json.loads(line)
            command = request["execute"]
            args = request["arguments"]
            if command == "guest-sync-delimited":
                stream.write(b"\xff")
                value = args["id"]
            elif command == "guest-ping":
                value = {}
            elif command == "guest-exec":
                pending_command = args["path"] == "job.exe"
                workspace_status = None
                if workspace_exit_code is not None and "-EncodedCommand" in args["arg"]:
                    workspace_status = workspace_command(args["arg"], workspace_files, workspace_exit_code)
                elif pending_command:
                    record("guest", args=args["arg"])
                else:
                    record("provision")
                value = {"pid": 42}
            elif command == "guest-exec-status":
                if pending_command and scenario == "cancel":
                    time.sleep(60)
                if workspace_status is not None:
                    value = workspace_status
                elif pending_command and scenario == "combined-timeout":
                    value = {"exited": False}
                elif pending_command:
                    value = {
                        "exited": True,
                        "exitcode": {"large-exit": 256, "ordinary-failure": 23}.get(scenario, 0),
                        "out-data": base64.b64encode(b"guest output\n").decode(),
                        "err-data": base64.b64encode(b"guest diagnostics\n").decode(),
                    }
                else:
                    value = {"exited": True, "exitcode": 11 if scenario == "unready" else 0}
            elif command == "guest-file-open":
                assert workspace_exit_code is not None
                path = args["path"]
                if args["mode"] == "rb" and path not in workspace_files:
                    send_json(stream, {
                        "error": {"class": "GenericError", "desc": "guest artifact is missing"},
                        "id": request["id"],
                    })
                    continue
                contents = workspace_files[path] if args["mode"] == "rb" else b""
                open_file = (path, io.BytesIO(contents))
                value = 1
            elif command == "guest-file-write":
                data = base64.b64decode(args["buf-b64"])
                value = {"count": open_file[1].write(data), "eof": False}
            elif command == "guest-file-read":
                data = open_file[1].read(args["count"])
                value = {"count": len(data), "eof": not data}
                if data:
                    value["buf-b64"] = base64.b64encode(data).decode()
            elif command == "guest-file-close":
                path, contents = open_file
                workspace_files[path] = contents.getvalue()
                open_file = None
                value = {}
            else:
                raise AssertionError(f"unexpected guest agent command {command}")
            send_json(stream, {"return": value, "id": request["id"]})

    def serve(server, handler):
        with server:
            while True:
                client, _ = server.accept()
                with client, client.makefile("rwb", buffering=0) as stream:
                    try:
                        handler(stream)
                    except (BrokenPipeError, ConnectionResetError):
                        pass

    qmp, guest = listen("qmp.sock"), listen("agent.sock")
    threading.Thread(target=serve, args=(qmp, monitor), daemon=True).start()
    serve(guest, agent)


def run_fake(tool):
    record("spawn", tool=tool, started=proc_start_time(os.getpid()))
    scenario = os.environ["WINVM_TEST_SCENARIO"]
    if tool == "prepare-media":
        prepare_media(scenario)
    elif tool == "qemu-img":
        Path(sys.argv[-2]).touch()
    elif tool == "swtpm":
        with listen("tpm.sock"):
            time.sleep(60)
    elif tool == "qemu":
        qemu(scenario)


class JobLifecycle(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory(prefix="winvm-job-test-")
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        self.temp = self.root / "tmp"
        self.temp.mkdir()
        self.persistent = self.root / "persistent"
        self.persistent.mkdir()
        (self.persistent / "sentinel").touch()
        self.iso = self.root / "source.iso"
        self.iso.touch()
        tools = {}
        for name in TOOLS:
            tool = self.root / name
            tools[name] = str(tool)
            tool.write_text(
                f"#!{sys.executable}\n"
                "from runpy import run_path\n"
                f"run_path({str(Path(__file__).resolve())!r})['run_fake']({name!r})\n"
            )
            tool.chmod(0o700)
        self.profile = self.root / "profile.json"
        self.profile.write_text(json.dumps({
            "name": "winvm",
            "cpus": 2,
            "memoryMiB": 4096,
            "diskGiB": 80,
            "imageName": "Windows 11 Enterprise LTSC",
            "localUser": "winvm",
            "qemu": tools["qemu"],
            "qemuImg": tools["qemu-img"],
            "swtpm": tools["swtpm"],
            "firmware": str(self.iso),
            "variablesMs": str(self.iso),
            "virtioIso": str(self.iso),
        }))
        self.builder = tools["prepare-media"]
        self.children = {}
        self.addCleanup(self.cleanup_children)

    def start_job(
        self,
        scenario,
        timeout,
        gate=None,
        preexec_fn=None,
        *,
        cache=None,
        json_result=False,
        options=(),
    ):
        events = self.root / f"{len(self.children)}.jsonl"
        events.touch()
        env = {
            **os.environ,
            "TMPDIR": str(self.temp),
            "WINVM_PROFILE": str(self.profile),
            "WINVM_PREPARE_MEDIA": self.builder,
            "WINVM_STATE_DIR": str(self.persistent),
            "WINVM_PASSWORD_FILE": str(self.root / "missing-password"),
            "WINVM_TEST_EVENTS": str(events),
            "WINVM_TEST_SCENARIO": scenario,
        }
        if gate is not None:
            env["WINVM_TEST_GATE"] = str(gate)
        process = subprocess.Popen(
            [
                BINARY, "run", "--iso", str(self.iso), "--timeout", timeout,
                *(["--base-cache", str(cache)] if cache is not None else []),
                *(["--json"] if json_result else []),
                *options, "--", "job.exe", "one argument", "",
            ],
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            preexec_fn=preexec_fn,
            start_new_session=True,
        )
        self.children[process] = events
        return process

    def events(self, process):
        data = self.children[process].read_bytes()
        return [json.loads(line) for line in data.split(b"\n")[:-1]]

    def wait_event(self, process, kind):
        for _ in range(300):
            if found := [event for event in self.events(process) if event["event"] == kind]:
                return found[0]
            if process.poll() is not None:
                result = process.communicate(timeout=2)
                self.fail(f"winvm exited early with {process.returncode}: {result!r}\n{self.events(process)}")
            time.sleep(0.02)
        self.fail(f"no {kind} event from winvm: {self.events(process)}")

    def live_helpers(self, process):
        pids = []
        for event in self.events(process):
            if event["event"] not in {"spawn", "descendant"}:
                continue
            pid = event["pid"]
            if proc_start_time(pid) == event["started"]:
                pids.append(pid)
        return pids

    def cleanup_children(self):
        for process in self.children:
            if process.poll() is None:
                process.kill()
            for pid in self.live_helpers(process):
                try:
                    os.kill(pid, signal.SIGKILL)
                except ProcessLookupError:
                    pass
            process.communicate(timeout=5)

    def assert_reclaimed(self, process):
        self.assertEqual(list(self.temp.iterdir()), [])
        self.assertEqual(sorted(path.name for path in self.persistent.iterdir()), ["sentinel"])
        self.assertEqual(self.live_helpers(process), [])

    def assert_timeout(self, process, json_result=False):
        stdout, stderr = process.communicate(timeout=8)
        self.assertEqual(process.returncode, 124, (stdout, stderr))
        if json_result:
            result = json.loads(stdout)
            self.assertEqual(result["outcome"], "timeout")
            self.assertIsNone(result["exitCode"])
            self.assertEqual(result["error"], "job deadline exceeded")
        else:
            self.assertIn(b"job deadline exceeded", stderr)
        self.assert_reclaimed(process)

    def test_parallel_jobs_generate_distinct_private_credentials_and_return_guest_results(self):
        gate = self.root / "gate"
        jobs = [self.start_job("ordinary-failure", "15s", gate) for _ in range(2)]
        preparations = [self.wait_event(job, "prepare") for job in jobs]
        self.assertEqual(len({event["state"] for event in preparations}), 2)
        self.assertEqual(len({event["password_digest"] for event in preparations}), 2)
        for event in preparations:
            self.assertEqual(Path(event["state"]).parent, self.temp)
            self.assertEqual(event["state_mode"], 0o700)
            self.assertEqual(event["password_mode"], 0o600)
            self.assertTrue(event["password_ok"])
        gate.touch()
        for job in jobs:
            stdout, stderr = job.communicate(timeout=10)
            self.assertEqual(job.returncode, 1, (stdout, stderr))
            self.assertEqual(stdout, b"guest output\n")
            self.assertIn(b"guest diagnostics\n", stderr)
            self.assertEqual(self.wait_event(job, "guest")["args"], ["one argument", ""])
        for job in jobs:
            self.assert_reclaimed(job)

    def test_json_preserves_the_exit_code_and_both_log_streams(self):
        for scenario, code, status, outcome in [
            ("success", 0, 0, "success"),
            ("large-exit", 256, 1, "testFailure"),
        ]:
            with self.subTest(scenario=scenario):
                job = self.start_job(scenario, "10s", json_result=True)
                stdout, stderr = job.communicate(timeout=10)
                self.assertEqual(job.returncode, status, (stdout, stderr))
                result = json.loads(stdout)
                self.assertEqual(result["schemaVersion"], 1)
                self.assertEqual(result["outcome"], outcome)
                self.assertEqual(result["exitCode"], code)
                self.assertEqual(base64.b64decode(result["stdoutBase64"]), b"guest output\n")
                self.assertEqual(base64.b64decode(result["stderrBase64"]), b"guest diagnostics\n")
                if scenario == "large-exit":
                    self.assertIn(b"installer diagnostics", stderr)
                self.assert_reclaimed(job)

    def test_workspace_artifacts_and_job_outcomes(self):
        artifact = "-reports/test result.log"
        missing = "reports/missing.xml"
        cases = [
            ("workspace-artifact", False, 1, 23, "testFailure"),
            ("workspace-artifact", True, 1, 23, "testFailure"),
            ("workspace-success", True, 125, 0, "hostError"),
        ]
        for index, (scenario, request_missing, status, exit_code, outcome) in enumerate(cases):
            with self.subTest(scenario=scenario, request_missing=request_missing):
                workspace = self.root / f"test workspace {index}"
                source = workspace / "inputs" / "fixture.dat"
                source.parent.mkdir(parents=True)
                source.write_bytes(b"\x00input\xff")
                options = ["--workspace", str(workspace)]
                if request_missing:
                    options.append(f"--artifact={missing}")
                options.append(f"--artifact={artifact}")

                job = self.start_job(scenario, "15s", json_result=True, options=options)
                stdout, stderr = job.communicate(timeout=15)
                self.assertEqual(job.returncode, status, (stdout, stderr))
                result = json.loads(stdout)
                self.assertEqual(result["outcome"], outcome)
                self.assertEqual(result["exitCode"], exit_code)
                self.assertEqual(base64.b64decode(result["stdoutBase64"]), b"guest output\n")
                self.assertEqual(base64.b64decode(result["stderrBase64"]), b"guest diagnostics\n")
                if request_missing:
                    self.assertIn(f"copy artifact {missing}", result["error"])
                    self.assertFalse((workspace / missing).exists())
                else:
                    self.assertIsNone(result["error"])
                self.assertEqual((workspace / artifact).read_bytes(), b"report: \x00input\xff")
                self.assert_reclaimed(job)

    def test_workspace_cannot_include_the_base_cache(self):
        workspace = self.root / "workspace"
        workspace.mkdir()
        job = self.start_job(
            "setup-failed", "5s", cache=workspace / "base-cache", json_result=True,
            options=("--workspace", str(workspace)),
        )
        stdout, stderr = job.communicate(timeout=5)
        self.assertEqual(job.returncode, 125, (stdout, stderr))
        result = json.loads(stdout)
        self.assertEqual(result["outcome"], "hostError")
        self.assertIn(
            "workspace and Windows base cache directories must not overlap", result["error"]
        )
        self.assertEqual(self.events(job), [])
        self.assert_reclaimed(job)

    def test_setup_timeout_reclaims_the_media_builder_and_its_descendant(self):
        job = self.start_job("prepare-timeout", "2s")
        self.wait_event(job, "descendant")
        self.assert_timeout(job)

    def test_setup_failure_removes_the_job_state(self):
        job = self.start_job("setup-failed", "5s", json_result=True)
        stdout, stderr = job.communicate(timeout=5)
        self.assertEqual(job.returncode, 125, (stdout, stderr))
        result = json.loads(stdout)
        self.assertEqual(result["outcome"], "hostError")
        self.assertIsNone(result["exitCode"])
        self.assertIn("Windows media preparation failed", result["error"])
        self.assert_reclaimed(job)

    def test_cache_waiter_timeout_leaves_the_builder_running(self):
        cache = self.root / "base-cache"
        builder = self.start_job("prepare-timeout", "15s", cache=cache)
        self.wait_event(builder, "descendant")
        entry, = cache.iterdir()
        abandoned, = entry.glob("build-*")

        waiter = self.start_job("success", "1s", cache=cache, json_result=True)
        stdout, stderr = waiter.communicate(timeout=5)
        self.assertEqual(waiter.returncode, 124, (stdout, stderr))
        result = json.loads(stdout)
        self.assertEqual(result["outcome"], "timeout")
        self.assertIn("job deadline exceeded", result["error"])
        self.assertEqual(self.events(waiter), [])
        self.assertIsNone(builder.poll())
        self.assertTrue(abandoned.is_dir())

        builder.send_signal(signal.SIGTERM)
        stdout, stderr = builder.communicate(timeout=5)
        self.assertEqual(builder.returncode, 143, (stdout, stderr))
        self.assert_reclaimed(builder)
        self.assertFalse((entry / "base").exists())

        retry = self.start_job("setup-failed", "5s", cache=cache)
        stdout, stderr = retry.communicate(timeout=5)
        self.assertEqual(retry.returncode, 125, (stdout, stderr))
        self.assertIn(b"Windows media preparation failed", stderr)
        self.assert_reclaimed(retry)
        self.assertFalse(abandoned.exists())
        self.assertFalse((entry / "base").exists())

    def test_readiness_timeout_reclaims_qemu_and_tpm(self):
        job = self.start_job("unready", "4s")
        self.wait_event(job, "provision")
        self.assert_timeout(job)
        self.assertFalse(any(e["event"] == "guest" for e in self.events(job)))

    def test_execution_timeout_uses_the_remaining_setup_budget(self):
        start = time.monotonic()
        job = self.start_job("combined-timeout", "6s", json_result=True)
        self.wait_event(job, "guest")
        self.assert_timeout(job, json_result=True)
        self.assertLess(time.monotonic() - start, 7.5)

    def test_sigterm_reclaims_a_running_guest(self):
        job = self.start_job("cancel", "15s", json_result=True)
        self.wait_event(job, "guest")
        job.send_signal(signal.SIGTERM)
        stdout, stderr = job.communicate(timeout=5)
        self.assertEqual(job.returncode, 143, (stdout, stderr))
        self.assertEqual(json.loads(stdout)["outcome"], "cancelled")
        self.assert_reclaimed(job)

    def test_sigterm_reclaims_setup_with_blocked_signal_and_closed_stderr(self):
        def block_sigterm():
            signal.pthread_sigmask(signal.SIG_BLOCK, {signal.SIGTERM})

        job = self.start_job("prepare-timeout", "15s", preexec_fn=block_sigterm)
        self.wait_event(job, "descendant")
        job.stderr.close()
        job.stderr = None
        job.send_signal(signal.SIGTERM)
        job.wait(timeout=5)
        self.assertEqual(job.returncode, 143)
        self.assert_reclaimed(job)

    def test_launcher_group_death_reclaims_setup_and_running_guest(self):
        for scenario, event in [("prepare-timeout", "descendant"), ("cancel", "guest")]:
            with self.subTest(scenario=scenario):
                job = self.start_job(scenario, "15s")
                self.wait_event(job, event)
                os.killpg(job.pid, signal.SIGKILL)
                job.communicate(timeout=5)
                self.assertEqual(job.returncode, -signal.SIGKILL)
                self.assert_reclaimed(job)


if __name__ == "__main__":
    if len(sys.argv) < 2:
        sys.exit(f"Usage: {sys.argv[0]} BINARY [unittest options]")
    BINARY = str(Path(sys.argv.pop(1)).resolve(strict=True))
    unittest.main()

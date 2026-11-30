import os
from pathlib import Path
import pty
import select
import stat
import subprocess
import sys
import tempfile
import termios


def check_terminal(path, typed, expected):
    master, terminal = pty.openpty()
    original = termios.tcgetattr(terminal)
    command = [sys.argv[1], "create-password-file", "--stdin", path]
    try:
        with subprocess.Popen(
            command, stdin=terminal, stdout=terminal, stderr=terminal
        ) as process:
            try:
                output = b""
                while b"Windows password: " not in output:
                    assert select.select([master], [], [], 5)[0], output
                    output += os.read(master, 4096)
                assert not termios.tcgetattr(terminal)[3] & (termios.ECHO | termios.ECHONL)
                if typed is None:
                    process.terminate()
                else:
                    os.write(master, typed)
                result = process.wait(timeout=5)
                assert termios.tcgetattr(terminal) == original
                while select.select([master], [], [], 0)[0]:
                    output += os.read(master, 4096)
                assert b"example-secret" not in output
                if expected is None:
                    status = 143 if typed is None else 125
                    assert result == status and not path.exists(), (result, output)
                else:
                    assert result == 0, (result, output)
                    assert path.read_bytes() == expected
                    assert stat.S_IMODE(path.stat().st_mode) == 0o600
            finally:
                if process.poll() is None:
                    process.kill()
    finally:
        os.close(master)
        os.close(terminal)


with tempfile.TemporaryDirectory() as temporary:
    directory = Path(temporary)
    password = "  café example-secret 密码  \n".encode()
    check_terminal(directory / "entered", password, password)
    check_terminal(directory / "interrupted", b"example-secret\x03", None)
    check_terminal(directory / "eof", b"\x04", None)
    check_terminal(directory / "terminated", None, None)

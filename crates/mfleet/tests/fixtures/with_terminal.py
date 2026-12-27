"""Run a CLI with a real terminal on either or both streams for tests."""

import errno
import os
import pty
import subprocess
import sys

streams, *command = sys.argv[1:]
master, slave = pty.openpty()
try:
    with subprocess.Popen(
        command,
        stdin=slave if "i" in streams else subprocess.DEVNULL,
        stdout=slave if "o" in streams else subprocess.PIPE,
        stderr=subprocess.PIPE,
    ) as child:
        os.close(slave)
        try:
            stdout, stderr = child.communicate(timeout=20)
        except subprocess.TimeoutExpired:
            child.kill()
            child.communicate()
            raise RuntimeError("CLI did not exit")
        if "o" in streams:
            chunks = []
            while True:
                try:
                    chunk = os.read(master, 4096)
                except OSError as error:
                    if error.errno != errno.EIO:
                        raise
                    break
                if not chunk:
                    break
                chunks.append(chunk)
            stdout = b"".join(chunks).replace(b"\r\n", b"\n")
        sys.stdout.buffer.write(stdout)
        sys.stderr.buffer.write(stderr)
        sys.exit(child.returncode)
finally:
    os.close(master)

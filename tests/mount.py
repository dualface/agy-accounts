#!/usr/bin/python3
"""Opt-in Linux integration test. Run after make install-helper with two existing accounts."""
import json
import os
from pathlib import Path
import select
import signal
import subprocess
import sys

if not __debug__:
    sys.exit("mount tests require Python assertions (disable -O and PYTHONOPTIMIZE)")

home = Path.home()
gemini = home / ".gemini"
real = gemini / "antigravity-cli"
config = home / ".config/antigravity"
exe = Path(os.environ.get("AGY_ACCOUNTS_BIN", "target/release/agy-accounts")).resolve()


def probe():
    n = os.environ["AGY_ACCOUNT"]
    base = home / ".agy-accounts" / n
    assert sys.argv[1:3] == ["--dangerously-skip-permissions", "--settings"]
    assert sys.argv[4:] == ["two words", ""]
    assert str(home) == os.environ["ORIGINAL_HOME"]
    assert os.getcwd() == os.environ["ORIGINAL_CWD"]
    assert str(os.getgroups()) == os.environ["ORIGINAL_GROUPS"]
    assert str(os.getuid()) == os.environ["ORIGINAL_UID"]
    assert str(os.isatty(0)) == os.environ["ORIGINAL_TTY"]
    assert gemini.samefile(base / "gemini-mnt")
    assert real.samefile(base / "mnt")
    assert config.samefile(base / "config-antigravity")
    assert (gemini / "antigravity-unified-session").exists() == (
        base / "gemini/antigravity-unified-session"
    ).exists()
    assert (real / os.environ["SHARED_DIR"]).stat().st_ino == int(os.environ["SHARED_INO"])
    status = dict(line.split(":", 1) for line in Path("/proc/self/status").read_text().splitlines())
    assert all(int(status[k], 16) == 0 for k in ("CapEff", "CapPrm", "CapInh", "CapAmb"))
    assert status["NoNewPrivs"].strip() == "1"
    subprocess.run([
        "bwrap", "--ro-bind", "/", "/", "--dev", "/dev", "--unshare-pid", "--proc", "/proc",
        "--", "/bin/sh", "-ec",
        'test "$1" -ef "$2" && test "$3" -ef "$4"', "sh",
        real, base / "mnt", config, base / "config-antigravity"
    ], check=True)
    print("ready", flush=True)
    signal.pause()


def test():
    status = subprocess.check_output([exe, "status", "--json"], timeout=5)
    if not json.loads(status)["running"]:
        sys.exit("start the regular daemon with agy-1 --help before running this test")
    accounts = sys.argv[1:] or ["1", "2"]
    assert len(set(accounts)) >= 2
    for n in accounts:
        assert n.isdecimal() and (home / ".agy-accounts" / n / "store").is_dir()
    shared = next(d for d in real.iterdir() if d.is_dir() and not d.is_symlink())
    env = dict(os.environ, AGY_ACCOUNTS_NO_AUTOSTART="1", AGY_BIN=str(Path(__file__).resolve()), ORIGINAL_HOME=str(home),
               ORIGINAL_CWD=os.getcwd(), ORIGINAL_GROUPS=str(os.getgroups()),
               ORIGINAL_UID=str(os.getuid()), ORIGINAL_TTY=str(os.isatty(0)),
               SHARED_DIR=shared.name, SHARED_INO=str(shared.stat().st_ino))
    helper = f"/usr/local/libexec/agy-mount-{os.getuid()}"
    for account, directory in [("0", home), ("../1", home), ("1", "/")]:
        result = subprocess.run([helper, account, str(os.getpid()), "/usr/bin/true"],
                                env=dict(env, HOME=str(directory)), capture_output=True)
        assert result.returncode != 0
    before = real.stat(), config.stat()
    children = []
    try:
        for n in accounts:
            children.append(subprocess.Popen([exe, "run", n, "--", "two words", ""],
                            env=env, start_new_session=True, stdout=subprocess.PIPE))
        for p in children:
            ready, _, _ = select.select([p.stdout], [], [], 15)
            assert ready, "probe timed out"
            line = p.stdout.readline()
            assert line == b"ready\n"
        for path, st in zip((real, config), before):
            assert os.path.samestat(path.stat(), st)
        os.killpg(children[0].pid, signal.SIGINT)
        code = children[0].wait(timeout=5)
        assert code == 130
        for p in children[1:]:
            p.kill()
            p.wait(timeout=5)
            # The helper execs the probe directly. Its stdout must close on parent death.
            output, _ = p.communicate(timeout=5)
            assert output == b""
    finally:
        for p in children:
            if p.poll() is None:
                p.kill()
                p.wait()
    print("mount tests passed")


if "AGY_ACCOUNT" in os.environ:
    try:
        probe()
    except KeyboardInterrupt:
        sys.exit(130)
else:
    test()

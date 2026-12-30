"""Start `mise nix ...` with a program that prints READY, then stop it in one way.

  interrupt_program.py HOW SIGNAL -- ARGUMENTS OF mise nix

HOW is `mise` (the signal goes to mise alone), `group` (to its process group), `twice` (to
mise alone, and again after two seconds), `late` (to its process group, but the supervisor
only runs again when mise has asked it to pass the signal on) or `terminal` (an interactive Bash starts mise, and
its terminal is closed; the signal is ignored). Prints the status of mise, how long it took
and what the program wrote after READY goes to the file `log`.
"""
import os, pty, signal, subprocess, sys, time

how, name, _, *command = sys.argv[1:]
command = ["mise", "nix", *command]
log = "log"
open(log, "wb").close()


def defaults():
    for one in (signal.SIGINT, signal.SIGTERM, signal.SIGHUP):
        signal.signal(one, signal.SIG_DFL)


def alive(pid):
    try:
        os.kill(pid, 0)
        return True
    except ProcessLookupError:
        return False


def wait_for(pid, name, is_right):
    """Until this line of /proc/PID/status is right."""
    deadline = time.monotonic() + 30
    while True:
        lines = dict(line.split(":", 1) for line in open(f"/proc/{pid}/status"))
        if is_right(lines[name].strip()):
            return
        if time.monotonic() > deadline:
            sys.exit(f"{name} of the supervisor is {lines[name].strip()}")
        time.sleep(0.01)


if how == "terminal":
    shell, terminal = pty.fork()
    if shell == 0:
        defaults()
        os.environ["PS1"] = "$ "
        os.execvp("bash", ["bash", "--norc", "--noprofile", "-i"])
    said = b""
    while b"$ " not in said:
        said += os.read(terminal, 1024)
    # The program ends with its output in a file, as nobody reads a closed terminal.
    words = " ".join("'" + word.replace("'", "'\\''") + "'" for word in command)
    os.write(terminal, f"sh -c 'echo $$ >pid; exec \"$@\"' sh {words} >{log}\n".encode())
    os.set_blocking(terminal, False)
    deadline = time.monotonic() + 90
    while b"READY" not in open(log, "rb").read():
        if time.monotonic() > deadline:
            sys.exit(f"mise did not start: {said} " + open(log).read())
        # A shell on macOS waits until its terminal has shown everything.
        try:
            said += os.read(terminal, 1024)
        except BlockingIOError:
            time.sleep(0.01)
    mise = int(open("pid").read())
    started = time.monotonic()
    os.close(terminal)
    os.waitpid(shell, 0)
    while alive(mise):
        if time.monotonic() - started > 20:
            os.kill(mise, signal.SIGKILL)
            sys.exit("mise did not end")
        time.sleep(0.01)
    status = "closed"
else:
    number = getattr(signal, name)
    mise = subprocess.Popen(command, stdin=subprocess.DEVNULL, stdout=open(log, "wb"),
                            stderr=subprocess.STDOUT, start_new_session=True, preexec_fn=defaults)
    while b"READY" not in open(log, "rb").read():
        if mise.poll() is not None:
            sys.exit("mise ended early: " + open(log).read())
        time.sleep(0.01)
    if how == "late":
        found = subprocess.run(["pgrep", "-P", str(mise.pid), "-f", "^.mise-flake-supervisor"],
                               capture_output=True, text=True, check=True)
        supervisor = int(found.stdout)
        os.kill(supervisor, signal.SIGSTOP)
        wait_for(supervisor, "State", lambda state: state.startswith("T"))
    started = time.monotonic()
    (os.killpg if how in ("group", "late") else os.kill)(mise.pid, number)
    if how == "late":
        # The group's signal, and mise's request, which is a real-time signal.
        both = lambda waiting: int(waiting, 16) >> number - 1 & 1 and int(waiting, 16) >> 31
        wait_for(supervisor, "ShdPnd", both)
        started = time.monotonic()
        os.kill(supervisor, signal.SIGCONT)
    if how == "twice":
        time.sleep(2)
        if mise.poll() is not None:
            sys.exit("mise did not wait for the program: " + open(log).read())
        started = time.monotonic()
        os.kill(mise.pid, number)
    try:
        # The slow program needs far longer on a busy computer.
        status = mise.wait(120)
    except subprocess.TimeoutExpired:
        mise.kill()
        sys.exit("mise did not end")
print(status, "fast" if time.monotonic() - started < 1.5 else "slow")

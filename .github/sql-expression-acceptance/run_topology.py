"""Run the frozen topology probes and remove the MySQL servers they own."""

import json
import os
from pathlib import Path
import shutil
import signal
import subprocess
import sys
import time


SCRIPTS = Path(__file__).resolve().parent
ROOT_PREFIX = "Owned fixture directory "


def run_logged(args: list[str], log: Path, timeout: int) -> None:
    with log.open("wb") as output:
        subprocess.run(args, stdout=output, stderr=subprocess.STDOUT, timeout=timeout, check=True)


def owned_mysql_pids(server: Path) -> list[int]:
    output = subprocess.check_output(["ps", "-axo", "pid=,command="], text=True)
    datadir = f"--datadir={server / 'db'}"
    owners = []
    for line in output.splitlines():
        pid, *command = line.split()
        if command and Path(command[0]).name == "mysqld" and datadir in command:
            owners.append(int(pid))
    return owners


def stop_server(server: Path) -> None:
    if not owned_mysql_pids(server):
        return
    label = server.name.split("-", 1)[0].replace(".", "")
    admin = Path(os.environ[f"SQLAERO_MYSQL_{label}_ROOT"]) / "bin/mysqladmin"
    try:
        subprocess.run(
            [str(admin), "--no-defaults", "--protocol=socket",
             f"--socket={server / 'mysql.sock'}", "--user=root", "shutdown"],
            check=False, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL, timeout=8,
        )
    except subprocess.TimeoutExpired:
        pass
    for pid in owned_mysql_pids(server):
        try:
            os.kill(pid, signal.SIGTERM)
        except ProcessLookupError:
            pass
    end = time.monotonic() + 10
    while owned_mysql_pids(server):
        if time.monotonic() >= end:
            raise RuntimeError(f"Owned MySQL fixture did not stop: {server.name}")
        time.sleep(0.1)


def run_fixture(evidence: Path, name: str, actions: tuple[str, ...]) -> None:
    startup = evidence / f"{name}-startup.log"
    records = evidence / f"{name}-instances.json"
    supplemental = name == "supplemental-behavior"
    options = ["--primary-only"] if supplemental else []
    if name == "election":
        options.append("--election")
    try:
        run_logged([sys.executable, str(SCRIPTS / "start_topology.py"), str(records), *options],
                   startup, 260)
        instances = json.loads(records.read_text())
        assert len(instances["instances"]) == (2 if supplemental else 4) and not instances["failures"]
        if supplemental:
            run_logged([sys.executable, str(SCRIPTS / "check_expression_entries.py"), str(records),
                        str(evidence / "callback-and-entry-results.json")],
                       evidence / "callback-and-entry.log", 180)
        for action in actions:
            run_logged([sys.executable, str(SCRIPTS / "test_topology.py"), str(records), action],
                       evidence / f"{action}.log", 180)
    finally:
        if startup.exists():
            roots = [Path(line.removeprefix(ROOT_PREFIX)).resolve()
                     for line in startup.read_text().splitlines() if line.startswith(ROOT_PREFIX)]
            if roots:
                primary = sys.exc_info()[1]
                root, = roots
                assert root.parent == Path("/private/tmp") and root.name.startswith("sqlaero-topo.")
                assert root.stat().st_uid == os.getuid()
                errors = []
                for server in sorted(root.iterdir()):
                    if not server.is_dir():
                        continue
                    try:
                        stop_server(server)
                    except (OSError, RuntimeError, ValueError) as error:
                        errors.append(str(error))
                    for log in ("initialize.log", "mysql.log", "process.log"):
                        if (server / log).is_file():
                            shutil.copyfile(server / log, evidence / f"{name}-{server.name}-{log}")
                if errors:
                    failure = RuntimeError(f"Topology cleanup failed for {name}: {errors}")
                    if primary is None:
                        raise failure
                    primary.add_note(str(failure))
                else:
                    shutil.rmtree(root)
                    (evidence / f"{name}-cleanup.json").write_text(
                        json.dumps({"temporary_data_removed": not root.exists(), "owned_root": str(root)}) + "\n"
                    )


def main() -> None:
    evidence = Path(sys.argv[1]).resolve()
    evidence.mkdir(parents=True, exist_ok=True)
    if "--supplemental-behavior" in sys.argv[2:]:
        run_fixture(evidence, "supplemental-behavior", ())
        return
    run_fixture(evidence, "standard", ("components", "replica", "group"))
    run_fixture(evidence, "election", ("election",))


if __name__ == "__main__":
    main()

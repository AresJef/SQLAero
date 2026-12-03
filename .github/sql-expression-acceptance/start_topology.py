"""Start test-owned MySQL source/replica pairs with all listeners on loopback."""

import argparse
import json
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
import subprocess
import tempfile
import time

import sqlaero


def start(root: Path, version: str, role: str, server_id: int, port: int) -> dict[str, object]:
    server = Path(f"/opt/homebrew/opt/mysql@{version}/bin/mysqld")
    work = root / f"{version}-{role}"
    work.mkdir(mode=0o700)
    data = work / "db"
    data.mkdir(mode=0o700)
    files = work / "file"
    files.mkdir(mode=0o700)
    sock = work / "mysql.sock"
    pid_file = work / "mysql.pid"
    stdout = work / "process.log"
    log = work / "mysql.log"
    common = [str(server), "--no-defaults", f"--basedir={server.parent.parent}", f"--datadir={data}"]
    with stdout.open("wb") as output:
        subprocess.run(
            [*common, "--initialize-insecure", f"--log-error={work / 'initialize.log'}"],
            stdout=output, stderr=subprocess.STDOUT, timeout=180, check=True,
        )
        command = [
            *common, "--bind-address=127.0.0.1", "--mysqlx=0",
            f"--pid-file={pid_file}", f"--socket={sock}", f"--port={port}",
            f"--server-id={server_id}", "--report-host=127.0.0.1", f"--report-port={port}",
            f"--log-bin={work / 'binlog'}", f"--relay-log={work / 'relay'}",
            "--gtid-mode=ON", "--enforce-gtid-consistency=ON",
            "--log-replica-updates=ON", "--binlog-format=ROW",
            f"--secure-file-priv={files}", f"--log-error={log}",
            "--innodb-buffer-pool-size=64M",
        ]
        if role in ("source", "group-a", "group-b"):
            command.extend(["--plugin-load-add=group_replication.so", "--group-replication-start-on-boot=OFF"])
        process = subprocess.Popen(
            command, stdin=subprocess.DEVNULL, stdout=output, stderr=subprocess.STDOUT, start_new_session=True,
        )
    limit = time.monotonic() + 45.0
    while time.monotonic() < limit:
        if process.poll() is not None:
            raise RuntimeError(f"{work} exited with {process.returncode}. Read {log}")
        if sock.exists():
            try:
                with sqlaero.connect(unix_socket=str(sock), user="root", autocommit=True) as conn:
                    if conn.ping():
                        return {"version": version, "role": role, "socket": str(sock), "port": port,
                                "pid": process.pid, "files": str(files), "log": str(log), "owned_path": str(work)}
            except sqlaero.errors.SQLAeroError:
                pass
        time.sleep(0.2)
    raise RuntimeError(f"Server did not start: {log}")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("evidence", type=Path)
    parser.add_argument("--primary-only", action="store_true", help="One instance per MySQL version")
    parser.add_argument("--election", action="store_true", help="Fresh pairs for Group Replication")
    args = parser.parse_args()
    root = Path(tempfile.mkdtemp(prefix="sqlaero-topo.", dir="/private/tmp"))
    print(f"Owned fixture directory {root}", flush=True)
    if args.election:
        specs = [("8.4", "group-a", 843, 15784), ("8.4", "group-b", 844, 15884),
                 ("9.7", "group-a", 973, 15797), ("9.7", "group-b", 974, 15897)]
    else:
        specs = [("8.4", "source", 841, 15484), ("8.4", "replica", 842, 15584),
                 ("9.7", "source", 971, 15497), ("9.7", "replica", 972, 15597)]
    if args.primary_only:
        specs = [spec for spec in specs if spec[1] == "source"]
    records: list[dict[str, object]] = []
    failures: list[str] = []
    with ThreadPoolExecutor(max_workers=4) as pool:
        futures = [pool.submit(start, root, *spec) for spec in specs]
        for future in futures:
            try:
                records.append(future.result())
            except (OSError, RuntimeError, subprocess.SubprocessError) as exc:
                failures.append(str(exc))
    args.evidence.write_text(json.dumps({"root": str(root), "instances": records, "failures": failures}, indent=2))
    print(f"Ready: {len(records)}. Errors: {len(failures)}", flush=True)
    if failures:
        raise SystemExit(1)


if __name__ == "__main__":
    main()

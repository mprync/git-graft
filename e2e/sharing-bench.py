"""Measure ten concurrent checkout, edit, and test workflows per tool on macOS/APFS.

Downloads and one-time setup happen before measurement. Worktrees use warm
download caches and the same native compiler cache where applicable.
"""

import argparse
from concurrent.futures import ThreadPoolExecutor
from contextlib import contextmanager
from dataclasses import dataclass, field
from hashlib import sha256, sha3_256
from io import BytesIO
import json
import os
from pathlib import Path
import platform
import re
import resource
import shutil
import socket
from statistics import median
import subprocess
import sys
from tempfile import TemporaryDirectory
from threading import Event, Lock, Thread
from time import perf_counter, sleep
from urllib.request import urlopen
import zipfile


ROOT = Path(__file__).resolve().parent.parent
MARKER = "AGENT_VALUE"
SAMPLE_SECONDS = 0.05


def run(argv, cwd=ROOT, env=None):
    result = subprocess.run(argv, cwd=cwd, env=env, stdin=subprocess.DEVNULL,
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=180)
    if result.returncode:
        output = re.sub(r"[\da-f]{8}(?:-[\da-f]{4}){3}-[\da-f]{12}", "[redacted]", result.stdout)
        raise RuntimeError(f"{Path(argv[0]).name} exited {result.returncode}\n{output[-5000:]}")
    return result.stdout.strip()


def download(url):
    with urlopen(url, timeout=60) as response:
        return response.read()


@dataclass
class Fixture:
    root: Path
    binary: Path
    env: dict
    source: str = ""
    install: list = field(default_factory=list)
    verify: list = field(default_factory=list)
    plan: list = field(default_factory=list)
    inputs: dict = field(default_factory=dict)
    use_sccache: bool = False

    @property
    def repo(self):
        return self.root / "project"

    def write(self, name, data):
        path = self.repo / name
        path.parent.mkdir(parents=True, exist_ok=True)
        if isinstance(data, bytes):
            path.write_bytes(data)
        else:
            path.write_text(data)

    def command(self, argv, cwd=None, env=None):
        return run(argv, cwd or self.repo, self.env if env is None else env)

    def graft(self, *args):
        return json.loads(self.command([self.binary, "--repo", self.repo, "--json", *args]))


def npm(f):
    f.source = "main.js"
    packages = {"react": "19.1.0", "react-dom": "19.1.0", "vite": "7.1.3"}
    f.write("package.json", json.dumps({"name": "fixture", "version": "1.0.0", "private": True,
                                         "type": "module", "dependencies": packages}))
    f.write("index.html", '<!doctype html><div id="root"></div><script type="module" src="/main.js"></script>\n')
    f.write(f.source, "import React from 'react';\nimport {createRoot} from 'react-dom/client';\n"
                      "createRoot(document.getElementById('root')).render(React.createElement('p', null, 'agent-AGENT_VALUE'));\n")
    f.write("verify.mjs", "import assert from 'node:assert/strict';\n"
                           "import {readFileSync,readdirSync} from 'node:fs';\n"
                           "const files = readdirSync('dist/assets');\n"
                           "assert(files.some(f => readFileSync('dist/assets/' + f, 'utf8').includes('agent-' + process.argv[2])));\n")
    f.write(".gitignore", "node_modules/\ndist/\n")
    f.env["npm_config_cache"] = str(f.root / "npm")
    f.command(["npm", "install", "--ignore-scripts", "--no-audit", "--no-fund"])
    f.install = [["npm", "ci", "--offline", "--ignore-scripts", "--no-audit", "--no-fund"]]
    f.verify = [["node", "node_modules/vite/bin/vite.js", "build", "--logLevel", "error"],
                ["node", "verify.mjs", "{agent}"]]
    f.plan = [{"manager": "npm", "install_dir": "node_modules",
               "inputs": ["package.json", "package-lock.json"],
               "key": f"node-{f.command(['node', '--version'])}-{platform.machine()}"}]
    f.inputs = {**packages, "node": f.command(["node", "--version"]), "npm": f.command(["npm", "--version"]),
                "lock_sha256": sha256((f.repo / "package-lock.json").read_bytes()).hexdigest()}


def python(f):
    f.source = "app.py"
    f.write(f.source, "import sys\nsys.path.insert(0, 'vendor')\nimport numpy as np\n"
                      "assert int(np.arange(AGENT_VALUE).sum()) == int(sys.argv[1]) * (int(sys.argv[1]) - 1) // 2\n")
    f.write("requirements.txt", "numpy==2.4.5\n")
    f.write(".gitignore", "vendor/\n")
    wheels = f.root / "wheels"
    f.env.update({"OPENBLAS_NUM_THREADS": "1", "VECLIB_MAXIMUM_THREADS": "1", "OMP_NUM_THREADS": "1"})
    f.command([sys.executable, "-m", "pip", "--disable-pip-version-check", "download", "--only-binary=:all:",
               "--dest", wheels, "-r", "requirements.txt"])
    f.install = [[sys.executable, "-m", "pip", "--disable-pip-version-check", "install", "--no-index",
                  "--find-links", wheels, "--target", "vendor", "--no-compile", "-r", "requirements.txt"]]
    f.verify = [[sys.executable, "-B", "app.py", "{agent}"]]
    version = f.command([sys.executable, "--version"])
    f.plan = [{"manager": "python", "install_dir": "vendor", "inputs": ["requirements.txt"],
               "key": f"{version}-{platform.machine()}"}]
    f.inputs = {"numpy": "2.4.5", "python": version,
                "wheel_sha256": sha256(next(wheels.glob("*.whl")).read_bytes()).hexdigest()}


def sqlite(f):
    f.source = "app.c"
    archive = download("https://www.sqlite.org/2026/sqlite-amalgamation-3510300.zip")
    with zipfile.ZipFile(BytesIO(archive)) as data:
        source = data.read("sqlite-amalgamation-3510300/sqlite3.c")
        assert sha3_256(source).hexdigest() == "32d5424f97e0a7fc5ed2f6335afbb58be4e0298bd7117a34e39d345ff13d859e"
        f.write("sqlite3.c", source)
        f.write("sqlite3.h", data.read("sqlite-amalgamation-3510300/sqlite3.h"))
    f.write(f.source, '#include "sqlite3.h"\n#include <stdlib.h>\nint main(int argc, char **argv) {\n'
                      '  sqlite3 *db; sqlite3_stmt *query;\n'
                      '  if (argc != 2 || sqlite3_open(":memory:", &db) != SQLITE_OK) return 1;\n'
                      '  if (sqlite3_prepare_v2(db, "select ? * 2", -1, &query, 0) != SQLITE_OK) return 2;\n'
                      '  sqlite3_bind_int(query, 1, AGENT_VALUE);\n'
                      '  int ok = sqlite3_step(query) == SQLITE_ROW && sqlite3_column_int(query, 0) == 2 * atoi(argv[1]);\n'
                      '  sqlite3_finalize(query); sqlite3_close(db); return !ok;\n}\n')
    f.write(".gitignore", "vendor/\napp\n")
    flags = ["-O2", "-DSQLITE_THREADSAFE=0"]
    f.write("native.lock", "SQLite 3.51.3\n" + " ".join(flags) + "\n")
    f.install = [["mkdir", "-p", "vendor"], ["cc", *flags, "-c", "sqlite3.c", "-o", "vendor/sqlite3.o"],
                 ["ar", "rcs", "vendor/libsqlite3.a", "vendor/sqlite3.o"], ["rm", "vendor/sqlite3.o"]]
    f.verify = [["cc", "app.c", "vendor/libsqlite3.a", "-o", "app"], ["./app", "{agent}"]]
    version = f.command(["cc", "--version"]).splitlines()[0]
    f.plan = [{"manager": "sqlite", "install_dir": "vendor", "inputs": ["sqlite3.c", "sqlite3.h", "native.lock"],
               "key": f"{version}-{platform.machine()}"}]
    f.inputs = {"sqlite": "3.51.3", "compiler": version, "flags": flags}


def dotnet(f):
    f.source = "Program.cs"
    version = f.command(["dotnet", "--version"])
    framework = "net" + version.split(".")[0] + ".0"
    f.write("App.csproj", f'<Project Sdk="Microsoft.NET.Sdk"><PropertyGroup><OutputType>Exe</OutputType>'
                          f'<TargetFramework>{framework}</TargetFramework><NuGetAudit>false</NuGetAudit>'
                          '<UseSharedCompilation>false</UseSharedCompilation></PropertyGroup><ItemGroup>'
                          '<PackageReference Include="Newtonsoft.Json" Version="[13.0.4]" /></ItemGroup></Project>')
    f.write(f.source, "using Newtonsoft.Json;\n\ninternal static class Program\n{\n"
                      "    private static int Main(string[] args)\n    {\n"
                      "        var json = JsonConvert.SerializeObject(AGENT_VALUE * 2);\n"
                      "        return JsonConvert.DeserializeObject<int>(json) == int.Parse(args[0]) * 2 ? 0 : 1;\n"
                      "    }\n}\n")
    f.write(".gitignore", "obj/\nbin/\n")
    f.env.update({"DOTNET_CLI_HOME": str(f.root / "home"), "DOTNET_NOLOGO": "1", "DOTNET_CLI_TELEMETRY_OPTOUT": "1",
                  "DOTNET_GENERATE_ASPNET_CERTIFICATE": "false", "DOTNET_CLI_WORKLOAD_UPDATE_NOTIFY_DISABLE": "true",
                  "MSBUILDDISABLENODEREUSE": "1", "DOTNET_CLI_DO_NOT_USE_MSBUILD_SERVER": "1"})
    f.verify = [["dotnet", "build", "--nologo", "--disable-build-servers", "-v:q"],
                ["dotnet", f"bin/Debug/{framework}/App.dll", "{agent}"]]
    f.inputs = {"Newtonsoft.Json": "13.0.4", "dotnet": version}


def rust(f):
    f.source = "src/lib.rs"
    f.write("Cargo.toml", '[package]\nname="fixture"\nversion="0.1.0"\nedition="2021"\n'
                          '[dependencies]\nserde_json="=1.0.154"\nclap="=4.6.10"\n')
    f.write(f.source, "pub fn value() -> i64 { serde_json::json!(AGENT_VALUE).as_i64().unwrap() }\n"
                      "#[test] fn independently_edited() {\n"
                      "    assert_eq!(value(), std::env::var(\"BENCH_AGENT\").unwrap().parse::<i64>().unwrap());\n}\n")
    f.write(".gitignore", "target/\n")
    f.env.update({"RUSTC_WRAPPER": shutil.which("sccache"), "CARGO_INCREMENTAL": "0", "CARGO_BUILD_JOBS": "1",
                  "RUSTUP_HOME": os.environ.get("RUSTUP_HOME", str(Path.home() / ".rustup"))})
    f.plan = [{"manager": "compiler-cache", "cache_env": "SCCACHE_DIR"}]
    f.verify = [["cargo", "test", "--locked", "--offline", "--quiet"]]
    f.use_sccache = True
    f.inputs = {"serde_json": "1.0.154", "clap": "4.6.10", "rustc": f.command(["rustc", "--version"]),
                "sccache": f.command(["sccache", "--version"])}


@contextmanager
def compiler_cache(f):
    if not f.use_sccache:
        yield
        return
    with socket.socket() as listener:
        listener.bind(("127.0.0.1", 0))
        f.env["SCCACHE_SERVER_PORT"] = str(listener.getsockname()[1])
    env = {**f.env, "SCCACHE_START_SERVER": "1", "SCCACHE_NO_DAEMON": "1"}
    with (f.root / "sccache.log").open("w+") as log:
        server = subprocess.Popen(["sccache"], cwd=f.repo, env=env, stdout=log, stderr=log)
        try:
            for _ in range(100):
                if server.poll() is not None:
                    log.seek(0)
                    raise RuntimeError(log.read())
                with socket.socket() as probe:
                    if probe.connect_ex(("127.0.0.1", int(f.env["SCCACHE_SERVER_PORT"]))) == 0:
                        break
                sleep(0.02)
            else:
                raise RuntimeError("sccache server did not start")
            yield
        finally:
            if server.poll() is None:
                f.command(["sccache", "--stop-server"])
                server.wait(timeout=10)


def setup(f, name):
    start = perf_counter()
    f.repo.mkdir()
    f.command(["git", "init", "-q", "-b", "main"])
    FIXTURES[name](f)
    for command in f.install:
        f.command(command)
    if f.plan:
        f.write(".graftconfig", json.dumps({"dependencies": f.plan}))
    if f.use_sccache:
        f.command(["cargo", "generate-lockfile"])
    f.command(["git", "add", "."])
    f.command(["git", "commit", "-qm", "Benchmark fixture"])
    if f.plan:
        result = f.graft("deps", "setup")
        if f.install:
            assert result["managers"][0]["install"]["status"] == "registered", result
    provision = f.graft("add", "cache-setup")
    config = f.graft("status", "cache-setup", "--env")["dependency_cache_env"]
    if f.use_sccache:
        for key in ("SCCACHE_DIR", "CARGO_HOME"):
            f.env[key] = config[key]
        f.command(["cargo", "fetch", "--locked"])
        f.inputs["lock_sha256"] = sha256((f.repo / "Cargo.lock").read_bytes()).hexdigest()
        args = ["cargo", "test", "--locked", "--offline", "--no-run", "--quiet"]
        source = f.repo / f.source
        original = source.read_text()
        source.write_text(original.replace(MARKER, "0"))
        try:
            with compiler_cache(f):
                f.command(args)
        finally:
            source.write_text(original)
    if name == "csharp":
        f.env["NUGET_PACKAGES"] = config["NUGET_PACKAGES"]
        feed = f.root / "nuget-feed"
        feed.mkdir()
        package = feed / "newtonsoft.json.13.0.4.nupkg"
        package.write_bytes(download("https://api.nuget.org/v3-flatcontainer/newtonsoft.json/13.0.4/newtonsoft.json.13.0.4.nupkg"))
        f.command(["dotnet", "restore", "--source", feed, "--disable-build-servers", "-v:q"])
        package.unlink()
        f.verify[0] += [f"-p:RestoreSources={feed}"]
    assert provision["storage"]["backend"] == "clonefile", "the benchmark requires APFS clonefile"
    return round(perf_counter() - start, 4)


def workflow(f, arm, repeat, index, checkout_lock):
    name = f"{arm}-{repeat}-{index}"
    checkout_started = perf_counter()
    if arm != "worktree":
        args = ["--no-deps"] if arm == "graft-install" else []
        result = f.graft("add", name, *args)
        path = Path(result["path"])
        if arm == "graft" and f.install:
            [receipt] = result["storage"]["registered_dependencies"]
            assert receipt["status"] == "attached", receipt
    else:
        path = f.root / name
        # Git can read an incomplete commondir during concurrent registration.
        # Serialize metadata creation only. Both arms check out files in parallel.
        with checkout_lock:
            f.command(["git", "worktree", "add", "-q", "--detach", "--no-checkout", path, "HEAD"])
        f.command(["git", "restore", "--source=HEAD", "--staged", "--worktree", "--", "."], path)
    checkout_seconds = perf_counter() - checkout_started
    install_started = perf_counter()
    if arm != "graft":
        for command in f.install:
            f.command(command, path)
    install_seconds = perf_counter() - install_started
    source = path / f.source
    source.write_text(source.read_text().replace(MARKER, str(index)))
    env = {**f.env, "BENCH_AGENT": str(index)}
    for command in f.verify:
        argv = [str(arg).replace("{agent}", str(index)) for arg in command]
        f.command(argv, path, env)
    return checkout_seconds, install_seconds


def process_rss(stop, samples, sampling_cpu):
    while not stop.is_set():
        child = subprocess.Popen(["ps", "-axo", "pid=,ppid=,rss="], stdout=subprocess.PIPE, text=True)
        with child.stdout:
            output = child.stdout.read()
        _, status, usage = os.wait4(child.pid, 0)
        child.returncode = os.waitstatus_to_exitcode(status)
        sampling_cpu.append(usage.ru_utime + usage.ru_stime)
        by_parent = {}
        for line in output.splitlines():
            pid, parent, rss = map(int, line.split())
            if pid != child.pid:
                by_parent.setdefault(parent, []).append((pid, rss))
        queue = [os.getpid()]
        total = 0
        while queue:
            for pid, rss in by_parent.get(queue.pop(), []):
                total += rss
                queue.append(pid)
        samples.append(total)
        stop.wait(SAMPLE_SECONDS)


def cpu_time():
    usage = resource.getrusage(resource.RUSAGE_CHILDREN)
    return usage.ru_utime + usage.ru_stime


def batch(f, arm, repeat, agents):
    peak_samples = []
    sampling_cpu = []
    stop = Event()
    observer = Thread(target=process_rss, args=(stop, peak_samples, sampling_cpu))
    cpu = cpu_time()
    started = perf_counter()
    observer.start()
    try:
        with compiler_cache(f):
            checkout_lock = Lock()
            with ThreadPoolExecutor(max_workers=agents) as workers:
                jobs = [workers.submit(workflow, f, arm, repeat, i + 1, checkout_lock) for i in range(agents)]
                timings = [job.result() for job in jobs]
            if f.use_sccache:
                stats = json.loads(f.command(["sccache", "--show-stats", "--stats-format", "json"]))["stats"]
    finally:
        stop.set()
        observer.join()
    sample = {"wall_seconds": round(perf_counter() - started, 4),
              "cpu_seconds": round(cpu_time() - cpu - sum(sampling_cpu), 4),
              "peak_rss_mib": round(max(peak_samples) / 1024, 2),
              "median_task_checkout_seconds": round(median(t[0] for t in timings), 4),
              "median_task_install_seconds": round(median(t[1] for t in timings), 4)}
    if f.use_sccache:
        hits = stats["cache_hits"]["counts"].get("Rust", 0)
        assert hits >= agents, f"expected Rust compiler cache hits, got {hits}"
        sample["compiler_cache_hits"] = hits
    print(f"  {arm} {repeat + 1}: {sample}", flush=True)
    return sample


FIXTURES = {"javascript": npm, "python": python, "c": sqlite, "csharp": dotnet, "rust": rust}


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, default=ROOT / "target/release/git-graft")
    parser.add_argument("--output", type=Path, default=ROOT / "target/e2e/sharing-bench.json")
    parser.add_argument("--tools", nargs="+", choices=FIXTURES, default=list(FIXTURES))
    parser.add_argument("--agents", type=int, default=10)
    parser.add_argument("--rounds", type=int, default=4)
    parser.add_argument("--baseline", choices=("worktree", "graft-install"), default="worktree",
                        help="Compare attachment with a worktree or a fresh graft using the normal install")
    args = parser.parse_args()
    assert args.agents > 0 and args.rounds > 0
    assert platform.system() == "Darwin", "the benchmark requires macOS/APFS"
    binary = args.bin.resolve(strict=True)
    results = {}
    for name in args.tools:
        print(name, flush=True)
        with TemporaryDirectory(prefix=f"graft-sharing-{name}-") as directory:
            root = Path(directory).resolve()
            home = root / "home"
            home.mkdir()
            env = {key: value for key, value in os.environ.items()
                   if not key.startswith(("GIT_", "GRAFT_", "CARGO_", "SCCACHE_", "RUSTC_", "NUGET_", "npm_config_"))}
            env.update({"HOME": str(home), "XDG_CONFIG_HOME": str(home / ".config"),
                        "XDG_CACHE_HOME": str(home / ".cache"), "RUSTUP_HOME": str(Path.home() / ".rustup"),
                        "GIT_CONFIG_GLOBAL": str(root / "gitconfig"), "GIT_CONFIG_NOSYSTEM": "1",
                        "GIT_AUTHOR_NAME": "Benchmark", "GIT_AUTHOR_EMAIL": "bench@example.invalid",
                        "GIT_COMMITTER_NAME": "Benchmark", "GIT_COMMITTER_EMAIL": "bench@example.invalid",
                        "GIT_GRAFT_NO_CLEANUP": "1"})
            fixture = Fixture(root, binary, env)
            preparation_seconds = setup(fixture, name)
            samples = {args.baseline: [], "graft": []}
            for repeat in range(args.rounds):
                order = (args.baseline, "graft") if repeat % 2 == 0 else ("graft", args.baseline)
                for arm in order:
                    samples[arm].append(batch(fixture, arm, repeat, args.agents))
            summary = {arm: {key: median([sample[key] for sample in rows]) for key in rows[0]}
                       for arm, rows in samples.items()}
            results[name] = {"tools": fixture.inputs, "preparation_seconds": preparation_seconds,
                             "samples": samples, "median": summary}
    scheduling = ("worktree metadata registration is serial; file checkout is parallel in both methods"
                  if args.baseline == "worktree" else "both arms create full grafts in parallel")
    report = {"agents": args.agents, "rounds": args.rounds, "rss_sampling_seconds": SAMPLE_SECONDS,
              "baseline": args.baseline, "checkout_scheduling": scheduling,
              "platform": f"macOS {platform.mac_ver()[0]} / APFS", "machine": run(["sysctl", "-n", "machdep.cpu.brand_string"]),
              "logical_cpus": os.cpu_count(), "ram_gib": int(run(["sysctl", "-n", "hw.memsize"])) / 2**30,
              "git": run(["git", "--version"]), "binary_sha256": sha256(binary.read_bytes()).hexdigest(),
              "workloads": results}
    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_text(json.dumps(report, indent=2) + "\n")


if __name__ == "__main__":
    main()

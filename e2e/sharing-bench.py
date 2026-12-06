"""Measure concurrent first builds and dependency reuse on macOS/APFS."""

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


def run(argv, cwd=ROOT, env=None, *, timeout=180):
    result = subprocess.run(argv, cwd=cwd, env=env, stdin=subprocess.DEVNULL,
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=timeout)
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
    build: list = field(default_factory=list)
    verify: list = field(default_factory=list)
    plan: list = field(default_factory=list)
    inputs: dict = field(default_factory=dict)
    use_sccache: bool = False
    clean_caches: dict = field(default_factory=dict)
    clean_build: list = field(default_factory=list)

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
    f.clean_caches = {"npm_config_cache": f.root / "npm"}
    f.build = [["node", "node_modules/vite/bin/vite.js", "build", "--logLevel", "error"]]
    f.verify = [["node", "verify.mjs", "{agent}"]]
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
                  "--find-links", wheels, "--target", "vendor", "--no-compile", "--no-cache-dir",
                  "-r", "requirements.txt"]]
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
    f.build = [["cc", "app.c", "vendor/libsqlite3.a", "-o", "app"]]
    f.verify = [["./app", "{agent}"]]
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
    f.build = [["dotnet", "build", "--nologo", "--disable-build-servers", "-v:q"]]
    f.verify = [["dotnet", f"bin/Debug/{framework}/App.dll", "{agent}"]]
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


def cpp(f):
    version = "11.2.0"
    archive = download(f"https://codeload.github.com/fmtlib/fmt/zip/refs/tags/{version}")
    with zipfile.ZipFile(BytesIO(archive)) as zipped:
        for name in zipped.namelist():
            relative = name.removeprefix(f"fmt-{version}/")
            if not name.endswith("/") and (relative.startswith("include/fmt/") or relative == "src/format.cc"):
                if ".." in Path(relative).parts:
                    raise ValueError(f"Unexpected member in fmt source archive: {name}")
                f.write(f"fmt/{relative}", zipped.read(name))
    f.source = "app.cc"
    f.write(f.source, '#include <fmt/format.h>\n#include <cstdlib>\n'
                      'int main(int argc, char **argv) {\n'
                      '  return argc != 2 || fmt::format("agent={}", AGENT_VALUE) != fmt::format("agent={}", std::atoi(argv[1]));\n}\n')
    f.write(".gitignore", "app\nvendor/\n")
    flags = ["-std=c++17", "-O2", "-Ifmt/include"]
    f.write("native.lock", f"fmt {version}\n" + " ".join(flags) + "\n")
    f.install = [["mkdir", "-p", "vendor"], ["c++", *flags, "-c", "fmt/src/format.cc", "-o", "vendor/format.o"],
                 ["ar", "rcs", "vendor/libfmt.a", "vendor/format.o"], ["rm", "vendor/format.o"]]
    f.build = [["c++", *flags, "app.cc", "vendor/libfmt.a", "-o", "app"]]
    f.verify = [["./app", "{agent}"]]
    compiler = f.command(["c++", "--version"]).splitlines()[0]
    inputs = ["native.lock", *sorted(str(path.relative_to(f.repo)) for path in (f.repo / "fmt").rglob("*") if path.is_file())]
    f.plan = [{"manager": "fmt", "install_dir": "vendor", "inputs": inputs, "key": f"{compiler}-{platform.machine()}"}]
    f.inputs = {"fmt": version, "compiler": compiler, "source_sha256": sha256(archive).hexdigest()}


def java(f):
    dependencies = ("jackson-core", "jackson-annotations", "jackson-databind")
    version = "2.19.2"
    packages = f.root / "packages"
    packages.mkdir()
    locked = {}
    f.install = [["mkdir", "-p", "vendor"]]
    for name in dependencies:
        jar = packages / f"{name}-{version}.jar"
        group = "com/fasterxml/jackson/core"
        jar.write_bytes(download(f"https://repo.maven.apache.org/maven2/{group}/{name}/{version}/{jar.name}"))
        locked[jar.name] = sha256(jar.read_bytes()).hexdigest()
        f.install.append(["cp", jar, "vendor"])
    f.source = "App.java"
    f.write(f.source, "import com.fasterxml.jackson.databind.ObjectMapper;\n"
                      "public class App {\n"
                      "  public static void main(String[] args) throws Exception {\n"
                      "    var mapper = new ObjectMapper();\n"
                      "    String value = mapper.writeValueAsString(AGENT_VALUE);\n"
                      "    if (mapper.readValue(value, int.class) != Integer.parseInt(args[0])) System.exit(1);\n  }\n}\n")
    f.write(".gitignore", "classes/\nvendor/\n")
    f.write("jars.lock", json.dumps(locked))
    f.build = [["mkdir", "-p", "classes"], ["javac", "-cp", "vendor/*", "-d", "classes", "App.java"]]
    f.verify = [["java", "-cp", "classes:vendor/*", "App", "{agent}"]]
    compiler = f.command(["javac", "-version"])
    f.plan = [{"manager": "java", "install_dir": "vendor", "inputs": ["jars.lock"], "key": compiler}]
    f.inputs = {"jackson": version, "javac": compiler, "jars": locked}


def php(f):
    version = "5.5.0"
    f.source = "app.php"
    f.write(f.source, "<?php\nrequire __DIR__ . '/vendor/autoload.php';\n"
                      "$parser = (new PhpParser\\ParserFactory())->createForNewestSupportedVersion();\n"
                      "$nodes = $parser->parse('<?php return AGENT_VALUE;');\n"
                      "exit($nodes[0]->expr->value === (int) $argv[1] ? 0 : 1);\n")
    f.write("composer.json", json.dumps({"require": {"nikic/php-parser": version}}))
    f.write(".gitignore", "vendor/\n")
    f.env["COMPOSER_CACHE_DIR"] = str(f.root / "composer")
    options = ["--no-interaction", "--no-plugins", "--no-scripts", "--no-progress", "--prefer-dist"]
    f.command(["composer", "update", *options])
    f.env["COMPOSER_DISABLE_NETWORK"] = "1"
    f.clean_caches = {"COMPOSER_CACHE_DIR": f.root / "composer"}
    f.install = [["composer", "install", *options]]
    f.verify = [["php", "app.php", "{agent}"]]
    version_string = f.command(["php", "--version"]).splitlines()[0]
    f.plan = [{"manager": "composer", "install_dir": "vendor", "inputs": ["composer.json", "composer.lock"],
               "key": f"{version_string}-{platform.machine()}"}]
    f.inputs = {"php-parser": version, "php": version_string,
                "composer": f.command(["composer", "--version"]).splitlines()[0]}


def golang(f):
    version = "v0.22.0"
    f.source = "main.go"
    f.write("go.mod", f"module example.invalid/fixture\n\ngo 1.23\n\nrequire golang.org/x/text {version}\n")
    f.write(f.source, 'package main\nimport ("os"; "strconv"; "golang.org/x/text/unicode/norm")\n'
                      'func main() { expected, err := strconv.Atoi(os.Args[1]); '
                      'if err != nil || expected != AGENT_VALUE || norm.NFC.String("e\\u0301") != "é" { os.Exit(1) } }\n')
    f.write(".gitignore", "app\n")
    initial_modules = f.root / "module-inputs"
    f.env.update({"GOTOOLCHAIN": "local", "GOPATH": str(f.root / "go"),
                  "GOMODCACHE": str(initial_modules), "GOCACHE": str(f.root / "go-setup")})
    f.command(["go", "mod", "download", "golang.org/x/text"])
    f.env.update({"GOSUMDB": "off", "GOPROXY": (initial_modules / "cache/download").as_uri()})
    f.clean_caches = {"GOCACHE": None, "GOMODCACHE": None}
    f.build = [["go", "build", "-p", "2", "-mod=readonly", "-o", "app", "."]]
    f.verify = [["./app", "{agent}"]]
    f.inputs = {"x/text": version, "go": f.command(["go", "version"])}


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
        empty = f.root / "nuget-empty-feed"
        empty.mkdir()
        f.clean_caches = {"NUGET_PACKAGES": None}
        f.clean_build = [[*f.build[0], f"-p:RestoreSources={feed}"]]
        f.build[0] += [f"-p:RestoreSources={empty}"]
    if name == "go":
        f.env.update({key: config[key] for key in ("GOCACHE", "GOMODCACHE")})
        source = f.repo / f.source
        original = source.read_text()
        source.write_text(original.replace(MARKER, "0"))
        try:
            for command in f.build:
                f.command(command)
        finally:
            source.write_text(original)
    assert provision["storage"]["backend"] == "clonefile", "the benchmark requires APFS clonefile"
    return round(perf_counter() - start, 4)


def workflow(f, arm, repeat, index, checkout_lock, private_caches):
    name = f"{arm}-{repeat}-{index}"
    env = {**f.env, **private_caches, "BENCH_AGENT": str(index)}
    checkout_started = perf_counter()
    if arm in ("graft", "graft-install"):
        args = ["--no-deps"] if arm == "graft-install" else []
        result = f.graft("add", name, *args)
        path = Path(result["path"])
        if arm == "graft" and f.install:
            [receipt] = result["storage"]["registered_dependencies"]
            assert receipt["status"] == "attached", receipt
    elif arm == "worktree":
        path = f.root / name
        # Git can read an incomplete commondir during concurrent registration.
        # Serialize metadata creation only. Both arms check out files in parallel.
        with checkout_lock:
            f.command(["git", "worktree", "add", "-q", "--detach", "--no-checkout", path, "HEAD"])
        f.command(["git", "restore", "--source=HEAD", "--staged", "--worktree", "--", "."], path)
    else:
        path = f.root / name
        f.command(["git", "clone", "--quiet", "--shared", f.repo, path])
    checkout_seconds = perf_counter() - checkout_started
    install_started = perf_counter()
    if arm != "graft":
        for command in f.install:
            f.command(command, path, env)
    install_seconds = perf_counter() - install_started
    source = path / f.source
    source.write_text(source.read_text().replace(MARKER, str(index)))
    build_started = perf_counter()
    build = f.clean_build if arm == "git-clean" and f.clean_build else f.build
    for command in build:
        f.command(command, path, env)
    build_seconds = perf_counter() - build_started
    for command in f.verify:
        argv = [str(arg).replace("{agent}", str(index)) for arg in command]
        f.command(argv, path, env)
    return {"checkout_seconds": round(checkout_seconds, 4), "install_seconds": round(install_seconds, 4),
            "build_seconds": round(build_seconds, 4) if f.build else None,
            "workflow_seconds": round(perf_counter() - checkout_started, 4)}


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


def benchmark_environment(root):
    home = root / "home"
    home.mkdir()
    env = {key: value for key, value in os.environ.items()
           if not key.startswith(("GIT_", "GRAFT_", "CARGO_", "SCCACHE_", "RUSTC_", "NUGET_",
                                  "npm_config_", "COMPOSER_", "GO"))}
    env.update({"HOME": str(home), "XDG_CONFIG_HOME": str(home / ".config"),
                "XDG_CACHE_HOME": str(home / ".cache"), "RUSTUP_HOME": str(Path.home() / ".rustup"),
                "GIT_CONFIG_GLOBAL": str(root / "gitconfig"), "GIT_CONFIG_NOSYSTEM": "1",
                "GIT_AUTHOR_NAME": "Benchmark", "GIT_AUTHOR_EMAIL": "bench@example.invalid",
                "GIT_COMMITTER_NAME": "Benchmark", "GIT_COMMITTER_EMAIL": "bench@example.invalid",
                "GIT_GRAFT_NO_CLEANUP": "1"})
    return env


def application_build(f, name, path, lease, marker, configured=False):
    command = ["/usr/bin/time", "-p", "cargo", "build", "--locked", "--offline",
               "--bin", "git-graft", "--message-format=json"]
    env = {**f.env}
    if lease:
        if configured:
            # Keep the same private directories, but convey them to Cargo instead
            # of leaking per-graft CARGO_* values into every sccache key.
            launcher = (
                "import json, os, sys\n"
                "target = os.environ.pop('CARGO_TARGET_DIR')\n"
                "build = os.environ.pop('CARGO_BUILD_BUILD_DIR')\n"
                "args = [*sys.argv[1:], '--target-dir', target, '--config', "
                "'build.build-dir=' + json.dumps(build, ensure_ascii=False)]\n"
                "os.execvp(args[0], args)\n"
            )
            command = [sys.executable, "-B", "-c", launcher, *command]
        # Keep the lease out of subprocess arguments and benchmark output.
        env["GIT_GRAFT_LEASE"] = lease
        result = json.loads(run([f.binary, "--repo", f.repo, "--json", "exec", name, "--", *command],
                                cwd=f.repo, env=env, timeout=600))
        if not result["success"] or result["stdout_truncated"] or result["stderr_truncated"]:
            raise RuntimeError(f"{name}: Cargo failed or exceeded the output limit\n{result['stderr'][-3000:]}")
        output = result["stdout"] + "\n" + result["stderr"]
    else:
        output = run(command, cwd=path, env=env, timeout=600)
    seconds = float(re.search(r"^real ([\d.]+)$", output, re.MULTILINE)[1])
    records = [json.loads(line) for line in output.splitlines() if line.startswith("{")]
    artifacts = [record for record in records if record.get("reason") == "compiler-artifact"]
    [app] = [record for record in artifacts if record.get("executable") and record["target"]["name"] == "git-graft"]
    assert not app["fresh"], name
    if marker is not None:
        assert run([app["executable"], "--benchmark-marker"], cwd=path, env=f.env) == str(marker)
    return {"build_seconds": seconds,
            "dependency_units": len(artifacts) - 1,
            "cargo_fresh_dependencies": sum(record["fresh"] for record in artifacts)}


def application_task(f, arm, repeat, marker):
    name = f"{arm}-{repeat}-{marker}"
    lease = None
    started = perf_counter()
    if arm != "git-clean":
        receipt = f.graft("add", name)
        path, lease = Path(receipt["path"]), receipt["lease"]
    else:
        path = f.root / name
        f.command(["git", "clone", "--quiet", "--shared", f.repo, path])
    checkout_seconds = round(perf_counter() - started, 4)
    source = path / "src/main.rs"
    original = source.read_text()
    entry = "fn main() -> ExitCode {"
    assert original.count(entry) == 1
    source.write_text(original.replace(entry, entry + """
    if std::env::args().nth(1).as_deref() == Some("--benchmark-marker") {
        println!("%s");
        return ExitCode::SUCCESS;
    }
""" % marker, 1))
    result = application_build(f, name, path, lease, marker, arm == "graft-configured")
    return {**result, "checkout_seconds": checkout_seconds, "workflow_seconds": round(perf_counter() - started, 4)}


def rust_application(args, binary):
    assert shutil.which("sccache"), "sccache is required"
    arms = ("git-clean", "graft", "graft-configured")
    samples = {arm: [] for arm in arms}
    with TemporaryDirectory(prefix="graft-rust-build-") as directory:
        root = Path(directory).resolve()
        f = Fixture(root, binary, benchmark_environment(root), use_sccache=True)
        f.env.update({"CARGO_BUILD_JOBS": str(args.jobs_per_build), "LC_ALL": "C"})
        f.command(["git", "clone", "--quiet", "--shared", ROOT, f.repo], cwd=root)
        seed = f.graft("add", "warm-up")
        cache = f.graft("status", "warm-up", "--env")["dependency_cache_env"]
        f.env.update({key: cache[key] for key in ("CARGO_HOME", "SCCACHE_DIR")})
        f.command(["cargo", "fetch", "--locked"])
        with compiler_cache(f):
            seed_result = application_build(f, "warm-up", Path(seed["path"]), seed["lease"], None)
            configured = f.graft("add", "warm-up-configured")
            application_build(f, "warm-up-configured", Path(configured["path"]), configured["lease"],
                              None, configured=True)
        for repeat in range(args.rounds):
            for arm in arms if repeat % 2 == 0 else reversed(arms):
                # Restart the daemon so stats are scoped to this batch. The disk cache stays warm.
                f.use_sccache = arm != "git-clean"
                print(f"{arm} round {repeat + 1}: building {args.agents} applications", flush=True)
                with measured_resources() as sample:
                    with compiler_cache(f), ThreadPoolExecutor(max_workers=args.agents) as workers:
                        tasks = list(workers.map(lambda marker: application_task(f, arm, repeat, marker),
                                                 range(1, args.agents + 1)))
                        if f.use_sccache:
                            stats = json.loads(f.command(["sccache", "--show-stats", "--stats-format", "json"]))["stats"]
                            sample["compiler_cache_hits"] = stats["cache_hits"]["counts"].get("Rust", 0)
                            sample["compiler_cache_misses"] = stats["cache_misses"]["counts"].get("Rust", 0)
                            sample["not_cacheable"] = stats["not_cached"]
                sample["tasks"] = tasks
                assert all(task["dependency_units"] == seed_result["dependency_units"]
                           and task["cargo_fresh_dependencies"] == 0 for task in tasks), sample
                samples[arm].append(sample)
                print({key: value for key, value in sample.items() if key != "tasks"}, flush=True)
        report = {"agents": args.agents, "rounds": args.rounds, "jobs_per_build": args.jobs_per_build,
                  "platform": f"macOS {platform.mac_ver()[0]} / APFS",
                  "machine": f.command(["sysctl", "-n", "machdep.cpu.brand_string"]),
                  "git": f.command(["git", "--version"]), "rustc": f.command(["rustc", "--version"]),
                  "cargo": f.command(["cargo", "--version"]), "sccache": f.command(["sccache", "--version"]),
                  "revision": f.command(["git", "rev-parse", "HEAD"]),
                  "binary_sha256": sha256(binary.read_bytes()).hexdigest(),
                  "dependency_units": seed_result["dependency_units"], "samples": samples}
    return report


def checkout_caches(f, arm, repeat, index):
    if arm != "git-clean":
        return {}
    result = {}
    for variable, archives in f.clean_caches.items():
        destination = f.root / f"git-inputs-{repeat}-{index}" / variable
        if archives is None:
            destination.mkdir(parents=True)
        else:
            shutil.copytree(archives, destination)
        result[variable] = str(destination)
    return result


@contextmanager
def measured_resources():
    peak_samples = []
    sampling_cpu = []
    stop = Event()
    observer = Thread(target=process_rss, args=(stop, peak_samples, sampling_cpu))
    cpu = cpu_time()
    started = perf_counter()
    observer.start()
    sample = {}
    try:
        yield sample
    finally:
        stop.set()
        observer.join()
        sample.update({"wall_seconds": round(perf_counter() - started, 4),
                       "cpu_seconds": round(cpu_time() - cpu - sum(sampling_cpu), 4),
                       "peak_rss_mib": round(max(peak_samples) / 1024, 2)})


def batch(f, arm, repeat, agents):
    caches = [checkout_caches(f, arm, repeat, i) for i in range(1, agents + 1)]
    with measured_resources() as sample, compiler_cache(f):
        checkout_lock = Lock()
        with ThreadPoolExecutor(max_workers=agents) as workers:
            jobs = [workers.submit(workflow, f, arm, repeat, i + 1, checkout_lock, cache)
                    for i, cache in enumerate(caches)]
            timings = [job.result() for job in jobs]
        if f.use_sccache:
            stats = json.loads(f.command(["sccache", "--show-stats", "--stats-format", "json"]))["stats"]
    for phase in ("checkout", "install", "workflow"):
        sample[f"median_task_{phase}_seconds"] = round(median(task[f"{phase}_seconds"] for task in timings), 4)
    sample["tasks"] = timings
    if f.build:
        sample["median_task_build_seconds"] = round(median(t["build_seconds"] for t in timings), 4)
    if f.use_sccache:
        hits = stats["cache_hits"]["counts"].get("Rust", 0)
        assert hits >= agents, f"expected Rust compiler cache hits, got {hits}"
        sample["compiler_cache_hits"] = hits
    summary = {key: value for key, value in sample.items() if key != "tasks"}
    print(f"  {arm} {repeat + 1}: {summary}", flush=True)
    return sample


FIXTURES = {"javascript": npm, "python": python, "c": sqlite, "csharp": dotnet,
            "cpp": cpp, "java": java, "php": php, "go": golang, "rust": rust}
FIRST_BUILD_TOOLS = tuple(name for name in FIXTURES if name != "rust")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, default=ROOT / "target/release/git-graft")
    parser.add_argument("--output", type=Path)
    parser.add_argument("--tools", nargs="+", choices=FIXTURES)
    parser.add_argument("--agents", type=int, default=10)
    parser.add_argument("--rounds", type=int, default=4)
    parser.add_argument("--baseline", choices=("worktree", "graft-install", "git-clean"), default="worktree",
                        help="Compare with worktrees, grafts using normal installs, or Git with private caches")
    parser.add_argument("--rust-app", action="store_true", help="Measure building git-graft from fresh checkouts")
    parser.add_argument("--jobs-per-build", type=int, default=2, help="Cargo jobs per Rust application build")
    args = parser.parse_args()
    assert args.agents > 0 and args.rounds > 0
    assert platform.system() == "Darwin", "the benchmark requires macOS/APFS"
    binary = args.bin.resolve(strict=True)
    if args.output is None:
        filename = "rust-application-first-build.json" if args.rust_app else "sharing-bench.json"
        args.output = ROOT / "target/e2e" / filename
    if args.rust_app:
        assert args.jobs_per_build > 0
        report = rust_application(args, binary)
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(json.dumps(report, indent=2) + "\n")
        return
    results = {}
    tools = args.tools or (FIRST_BUILD_TOOLS if args.baseline == "git-clean"
                           else ("javascript", "python", "c", "csharp", "rust"))
    if args.baseline == "git-clean" and "rust" in tools:
        parser.error("use --rust-app for a first build of the full Rust application")
    for name in tools:
        print(name, flush=True)
        with TemporaryDirectory(prefix=f"graft-sharing-{name}-") as directory:
            root = Path(directory).resolve()
            fixture = Fixture(root, binary, benchmark_environment(root))
            preparation_seconds = setup(fixture, name)
            samples = {args.baseline: [], "graft": []}
            for repeat in range(args.rounds):
                order = (args.baseline, "graft") if repeat % 2 == 0 else ("graft", args.baseline)
                for arm in order:
                    samples[arm].append(batch(fixture, arm, repeat, args.agents))
            summary = {arm: {key: median([sample[key] for sample in rows]) for key in rows[0] if key != "tasks"}
                       for arm, rows in samples.items()}
            results[name] = {"tools": fixture.inputs, "preparation_seconds": preparation_seconds,
                             "samples": samples, "median": summary}
    scheduling = {
        "worktree": "worktree metadata registration is serial; file checkout is parallel in both methods",
        "graft-install": "both arms create full grafts in parallel",
        "git-clean": "parallel grafts and Git clones with shared source objects and private build caches",
    }[args.baseline]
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

"""Draw the benchmark medians from e2e/sharing-bench.py."""

import argparse
import json
from pathlib import Path
from statistics import median

import matplotlib

matplotlib.use("Agg")
import matplotlib.pyplot as plt
from matplotlib.ticker import FuncFormatter, MultipleLocator


LABELS = {
    "javascript": ("JavaScript", "React + Vite", "Reuse installed packages"),
    "python": ("Python", "NumPy", "Reuse installed packages"),
    "c": ("C", "SQLite", "Reuse compiled library"),
    "csharp": ("C#", ".NET + NuGet", "Same package cache"),
    "rust": ("Rust", "Cargo + sccache", "Same compiler cache"),
    "cpp": ("C++", "{fmt}", "Reuse compiled library"),
    "java": ("Java", "Jackson", "Reuse installed JARs"),
    "php": ("PHP", "Composer + PHP-Parser", "Reuse installed packages"),
    "go": ("Go", "Go + x/text", "Reuse Go build cache"),
    "rust-app-default": ("Rust", "git-graft", "Default managed cache"),
    "rust-app-configured": ("Rust", "git-graft", "Cargo paths passed as flags"),
}


def include_rust(report, rust):
    assert report["baseline"] == "git-clean"
    for key in ("agents", "rounds", "platform", "machine", "git", "binary_sha256"):
        assert report[key] == rust[key], key

    def medians(arm):
        samples = rust["samples"][arm]
        result = {key: median(sample[key] for sample in samples)
                  for key in ("wall_seconds", "cpu_seconds", "peak_rss_mib")}
        result["median_task_build_seconds"] = median(
            median(task["build_seconds"] for task in sample["tasks"]) for sample in samples)
        return result

    baseline = medians("git-clean")
    for key, arm in (("rust-app-default", "graft"), ("rust-app-configured", "graft-configured")):
        report["workloads"][key] = {
            "median": {"git-clean": baseline, "graft": medians(arm)},
            "samples": {"git-clean": rust["samples"]["git-clean"], "graft": rust["samples"][arm]},
            "stack": f'git-graft · {rust["dependency_units"]} dependency units',
        }


def first_build_speedups(workloads):
    faster = {}
    for name, workload in workloads.items():
        samples = workload["samples"]
        if samples["graft"] and all(
            graft["wall_seconds"] < clean["wall_seconds"]
            for graft, clean in zip(samples["graft"], samples["git-clean"], strict=True)
        ):
            faster[name] = workload
    return dict(sorted(faster.items(), key=lambda entry:
                       entry[1]["median"]["graft"]["wall_seconds"]
                       / entry[1]["median"]["git-clean"]["wall_seconds"]))


def draw(report, output, *, speedups_only=False):
    ink, muted, paper = "#14221e", "#536761", "#f5f8f7"
    baseline, lower, higher = "#8a9b94", "#087c6b", "#a76834"
    comparison = report.get("baseline", "worktree")
    comparison_label = {"worktree": "worktree", "graft-install": "per-graft install",
                        "git-clean": "clean Git checkout"}[comparison]
    first_build = comparison == "git-clean"
    workloads = {key: value for key, value in report["workloads"].items()
                 if not value.get("validation_issue")}
    if speedups_only:
        workloads = first_build_speedups(workloads)
        if not workloads:
            raise ValueError("No first-build workload was faster in every round")
    metrics = [("Wall time", "wall_seconds", "s"), ("CPU time", "cpu_seconds", "s"),
               ("Peak process RSS", "peak_rss_mib", "MiB")]
    if first_build:
        metrics[0] = ("First-build batch", "wall_seconds", "s")
        metrics.insert(1, ("Build per task", "median_task_build_seconds", "s"))
    entries = [workload["median"] for workload in workloads.values()]
    if first_build:
        for key in ("c", "cpp"):
            if key in workloads:
                workload = workloads[key]
                # These fixtures compile the library in the installation step.
                for arm, samples in workload["samples"].items():
                    workload["median"][arm]["median_task_build_seconds"] = median(
                        median(task["install_seconds"] + task["build_seconds"] for task in sample["tasks"])
                        for sample in samples)
    greatest = max(entry["graft"][key] / entry[comparison][key]
                   for entry in entries for _, key, _ in metrics if key in entry[comparison])
    limit = max(1.21, greatest * 1.13)
    positions = [i * 1.12 for i in range(len(entries))]
    height = max(7, len(entries) * 1.24) if first_build else 6.3
    fig, axes = plt.subplots(1, len(metrics) + 1,
                             figsize=(16.5 if first_build else 13.6, height), facecolor=paper,
                             gridspec_kw={"width_ratios": [1.16] + [1.27] * len(metrics), "wspace": .24})
    top, bottom = (.86, .115) if first_build and not speedups_only else (.74, .21)
    title_y, subtitle_y = (.951, .92) if first_build and not speedups_only else (.91, .848)
    fig.subplots_adjust(left=.057, right=.96, top=top, bottom=bottom)
    chart_title = "First builds with shared dependencies" if first_build else "Dependency reuse under concurrency"
    if speedups_only:
        chart_title = "Faster first builds with shared dependencies"
    subtitle = (f'{report["agents"]} concurrent agent workflows per batch'
                f'  ·  Median of {report["rounds"]} runs per method')
    if speedups_only:
        subtitle = (f'{report["agents"]} concurrent fresh checkouts per batch'
                    f'  ·  Median of {report["rounds"]} runs per method'
                    '  ·  Workloads faster in every paired round')
    fig.text(.057, title_y, chart_title, fontsize=29, weight="bold", color=ink)
    fig.text(.057, subtitle_y, subtitle, fontsize=13, color=muted)
    for ax in axes:
        ax.set_facecolor(paper)
        ax.set_ylim(positions[-1] + .66, -.5)
        ax.set_yticks([])
        for spine in ax.spines.values():
            spine.set_visible(False)
    label_ax, *panels = axes
    label_ax.set_xlim(0, 1)
    label_ax.set_xticks([])
    for position, key in zip(positions, workloads, strict=True):
        language, stack, method = LABELS[key]
        stack = workloads[key].get("stack", stack)
        if first_build and key == "csharp":
            method = "Reuse shared NuGet store"
        label_ax.text(0, position - .24, language, fontsize=15, weight="bold", color=ink, va="center")
        label_ax.text(0, position + .04, stack, fontsize=10.5, color=muted, va="center")
        label_ax.text(0, position + .26, method, fontsize=9.5, color=muted, va="center")
    for ax, (title, key, unit) in zip(panels, metrics, strict=True):
        ax.set_title(title, loc="left", fontsize=15, weight="bold", color=ink, pad=13)
        ax.set_xlim(0, limit)
        ax.set_axisbelow(True)
        ax.xaxis.set_major_locator(MultipleLocator(.5 if limit < 2.6 else 1))
        ax.xaxis.set_major_formatter(FuncFormatter(lambda value, _: f"{value:g}×"))
        ax.tick_params(axis="x", length=0, labelsize=10, pad=8, labelcolor=muted)
        ax.axvline(1, color=baseline, linewidth=1, linestyle=(0, (3, 3)))
        for position, entry in zip(positions, entries, strict=True):
            if key not in entry[comparison]:
                ax.text(0, position - .12, "Interpreted", fontsize=10.5, color=muted, va="center")
                continue
            graft, reference = entry["graft"][key], entry[comparison][key]
            ratio = graft / reference
            ax.barh(position - .12, ratio, height=.23, color=lower if ratio <= 1 else higher, zorder=2)
            precision = 0 if unit == "MiB" else 2
            ax.text(0, position + .24, f"{graft:.{precision}f} / {reference:.{precision}f} {unit}",
                    fontsize=10.5, color=muted, va="center")
    legend_y, footnote_y = (.061, .038) if first_build and not speedups_only else (.113, .068)
    fig.text(.057, legend_y,
             f"Values are Graft / {comparison_label}. The dashed line marks the baseline.",
             fontsize=11, color=ink)
    footnote = ("Git starts with private build caches. RSS can count shared pages more than once." if first_build
                else "Warm caches. RSS sums worker processes and can count shared pages more than once.")
    if speedups_only:
        footnote = ("Dependencies prepared once per Graft project. Git uses private build caches. "
                    "RSS can count shared pages more than once.")
    fig.text(.057, footnote_y,
             f'{report["machine"]} · {report["ram_gib"]:g} GiB · {report["platform"]}  |  {footnote}',
             fontsize=9.8, color=muted)
    fig.savefig(output, dpi=150, facecolor=paper, metadata={"Title": chart_title})
    plt.close(fig)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("report", type=Path)
    parser.add_argument("output", type=Path)
    parser.add_argument("--rust-app", type=Path, help="Add full Rust application first builds")
    parser.add_argument("--speedups-only", action="store_true",
                        help="Show first builds that finished faster in every paired round")
    args = parser.parse_args()
    report = json.loads(args.report.read_text())
    if args.speedups_only and report.get("baseline") != "git-clean":
        parser.error("--speedups-only requires a git-clean first-build report")
    if args.rust_app:
        include_rust(report, json.loads(args.rust_app.read_text()))
    draw(report, args.output, speedups_only=args.speedups_only)


if __name__ == "__main__":
    main()

"""Draw the benchmark medians from e2e/sharing-bench.py."""

import argparse
import json
from pathlib import Path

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
}


def draw(report, output):
    ink, muted, paper = "#14221e", "#536761", "#f5f8f7"
    baseline, lower, higher = "#8a9b94", "#087c6b", "#a76834"
    comparison = report.get("baseline", "worktree")
    comparison_label = {"worktree": "worktree", "graft-install": "per-graft install"}[comparison]
    workloads = {key: value for key, value in report["workloads"].items()
                 if not value.get("validation_issue")}
    metrics = [("Wall time", "wall_seconds", "s"), ("CPU time", "cpu_seconds", "s"),
               ("Peak process RSS", "peak_rss_mib", "MiB")]
    entries = [workload["median"] for workload in workloads.values()]
    greatest = max(entry["graft"][key] / entry[comparison][key]
                   for entry in entries for _, key, _ in metrics)
    limit = max(1.21, greatest * 1.13)
    positions = [i * 1.12 for i in range(len(entries))]
    fig, axes = plt.subplots(1, 4, figsize=(13.6, 6.3), facecolor=paper,
                             gridspec_kw={"width_ratios": [1.01, 1.27, 1.27, 1.27], "wspace": .22})
    fig.subplots_adjust(left=.057, right=.96, top=.74, bottom=.21)
    fig.text(.057, .91, "Dependency reuse under concurrency", fontsize=29, weight="bold", color=ink)
    fig.text(.057, .848, f'{report["agents"]} concurrent agent workflows per batch'
                         f'  ·  Median of {report["rounds"]} runs per method', fontsize=13, color=muted)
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
            graft, reference = entry["graft"][key], entry[comparison][key]
            ratio = graft / reference
            ax.barh(position - .12, ratio, height=.23, color=lower if ratio <= 1 else higher, zorder=2)
            precision = 0 if unit == "MiB" else 2
            ax.text(0, position + .24, f"{graft:.{precision}f} / {reference:.{precision}f} {unit}",
                    fontsize=10.5, color=muted, va="center")
    fig.text(.057, .113, f"Values are Graft / {comparison_label}. The dashed line marks the baseline.",
             fontsize=11, color=ink)
    fig.text(.057, .068, f'{report["machine"]} · {report["ram_gib"]:g} GiB · {report["platform"]}  |  '
                        "Warm caches. RSS sums worker processes and can count shared pages more than once.",
             fontsize=9.8, color=muted)
    fig.savefig(output, dpi=150, facecolor=paper, metadata={"Title": "Dependency reuse under concurrency"})
    plt.close(fig)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("report", type=Path)
    parser.add_argument("output", type=Path)
    args = parser.parse_args()
    draw(json.loads(args.report.read_text()), args.output)


if __name__ == "__main__":
    main()

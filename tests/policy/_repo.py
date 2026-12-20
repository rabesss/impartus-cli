"""Shared helpers for the repository policy tests."""

import re
import subprocess
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[2]
WORKFLOWS = ROOT / ".github" / "workflows"


class _WorkflowLoader(yaml.SafeLoader):
    """SafeLoader that keeps `on`, `yes` and `no` as strings, as GitHub does."""


_WorkflowLoader.yaml_implicit_resolvers = {
    first: [
        (tag, regexp)
        for tag, regexp in resolvers
        if tag != "tag:yaml.org,2002:bool"
    ]
    for first, resolvers in yaml.SafeLoader.yaml_implicit_resolvers.items()
}
_WorkflowLoader.add_implicit_resolver(
    "tag:yaml.org,2002:bool",
    re.compile(r"^(?:true|True|TRUE|false|False|FALSE)$"),
    list("tTfF"),
)


def read(relative: str) -> str:
    return (ROOT / relative).read_text(encoding="utf-8").replace("\r\n", "\n")


def load_yaml_text(text: str):
    return yaml.load(text, Loader=_WorkflowLoader)


def workflow(name: str) -> dict:
    return load_yaml_text(read(f".github/workflows/{name}"))


def workflow_paths() -> list[Path]:
    paths = sorted(WORKFLOWS.glob("*.yml")) + sorted(WORKFLOWS.glob("*.yaml"))
    actions = ROOT / ".github" / "actions"
    if actions.exists():
        paths += sorted(actions.rglob("action.yml")) + sorted(actions.rglob("action.yaml"))
    return paths


def steps(job: dict) -> list[dict]:
    return job.get("steps") or []


def run_text(job: dict) -> str:
    return "\n".join(step.get("run", "") for step in steps(job))


def find_job(wf: dict, name: str) -> dict:
    for job in wf["jobs"].values():
        if job.get("name") == name:
            return job
    raise AssertionError(f"no job named {name!r}")


def checkout_steps(job: dict) -> list[dict]:
    return [s for s in steps(job) if str(s.get("uses", "")).startswith("actions/checkout@")]


def git(*args: str) -> subprocess.CompletedProcess:
    return subprocess.run(
        ["git", *args], cwd=ROOT, capture_output=True, text=True, check=False
    )


def tracked_files() -> list[str]:
    result = git("ls-files", "-z")
    assert result.returncode == 0, result.stderr
    return [p for p in result.stdout.split("\0") if p]


def rust_toolchain() -> str:
    return str(workflow("ci.yml")["env"]["RUST_TOOLCHAIN"])

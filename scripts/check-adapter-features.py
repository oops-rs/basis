"""Check each adapter's normal and build dependencies in its own Cargo invocation."""

from pathlib import Path
import subprocess

ROOT = Path(__file__).resolve().parents[1]
MODEL = {"http-providers"}
FULL = MODEL | {"builtin-files", "mcp", "a2a"}


def check(package, expected, *options):
    # A workspace-wide tree would include the CLI's request for the full SDK.
    lines = subprocess.check_output(
        [
            "cargo", "tree", "--locked", "--quiet", "--color", "never",
            "-p", package, *options,
            "-e", "normal,build", "--prefix", "none", "--format", "{p}|{f}",
        ],
        cwd=ROOT,
        text=True,
    ).splitlines()
    features = {}
    for line in lines:
        identity, enabled = line.removesuffix(" (*)").rsplit("|", 1)
        name = identity.split()[0]
        features.setdefault(name, set()).update(filter(None, enabled.split(",")))

    label = " ".join([package, *options])
    actual = features.get("basis")
    if actual != expected:
        raise SystemExit(f"{label} resolved basis {actual}, expected {expected}")

    # Detect a sibling dependency reactivating the same underlying clients.
    mentra = expected - {"default", "mcp"}
    if "mcp" in expected:
        mentra.add("mcp-client")
    if features.get("mentra") != mentra:
        raise SystemExit(f"{label} resolved mentra {features.get('mentra')}, expected {mentra}")
    if "builtin-files" not in expected:
        editors = {"similar", "glob-match"} & features.keys()
        if editors:
            raise SystemExit(f"{label} includes editor dependencies {editors}")
    print(f"{label} -> basis {sorted(actual)}")


if __name__ == "__main__":
    check("basis-host", set(), "--no-default-features")
    check(
        "basis-host", FULL - {"builtin-files"},
        "--no-default-features", "--features", "configured-source",
    )
    check("basis-tasks", MODEL, "--no-default-features")
    check("basis-a2a", MODEL)
    for feature in ("builtin-files", "mcp", "a2a-client"):
        sdk = "a2a" if feature == "a2a-client" else feature
        check("basis-a2a", MODEL | {sdk}, "--features", feature)
    check("basis-a2a", FULL, "--all-features")
    for package in ("basis-host", "basis-tasks"):
        check(package, FULL)
    for package in ("basis-acp", "basis-cli"):
        check(package, FULL | {"default"})

"""Build and verify immutable Artemis browser assets and their rebuildable source archive."""
import hashlib
import json
import os
from pathlib import Path
import re
import subprocess
import sys
import tarfile
from build_retrom_candidate import ROOT, digest, git, main as build_candidate

ASSETS = (
    "artemis.mjs",
    "artemis.wasm",
    "font.ttf",
    "LICENSE-MPL-2.0",
    "FONT-OFL.txt",
    "THIRD-PARTY-NOTICES.md",
)
REPOSITORY = "https://github.com/retrom-project/art3m1s-core"
BASELINE = "9c5670d45e993f4633a33132adb633cc5e1e4d3e"
TAG_PATTERN = r"retrom-core-g9c5670d45e99-r[1-9][0-9]*(-rc\.[1-9][0-9]*)?"
DEFAULT_BRANCH = "retrom/g9c5670d45e99"


def verify(output):
    metadata = json.loads((output / "rpg-runtime-release.json").read_text())
    expected = set(ASSETS) | {"artemis-source.tar.gz", "rpg-runtime-release.json"}
    if set(p.name for p in output.iterdir()) != expected:
        raise ValueError("ARTEMIS_RELEASE_FILE_SET_INVALID")
    if (
        metadata["schemaVersion"] != 1
        or metadata["repository"] != REPOSITORY
        or not re.fullmatch(TAG_PATTERN, metadata["tag"])
        or metadata["adapterAbi"] != "artemis-host-v1"
        or metadata["sourceCommits"] != {"engine": BASELINE}
    ):
        raise ValueError("ARTEMIS_RELEASE_IDENTITY_INVALID")
    rows = metadata["files"] + [metadata["sourceArchive"]]
    if len(rows) != len(ASSETS) + 1 or {r["filename"] for r in rows} != expected - {"rpg-runtime-release.json"}:
        raise ValueError("ARTEMIS_RELEASE_MANIFEST_INVALID")
    for row in rows:
        path = output / row["filename"]
        if path.stat().st_size != row["sizeBytes"] or digest(path) != row["sha256"]:
            raise ValueError("ARTEMIS_RELEASE_HASH_MISMATCH: " + row["filename"])
    with tarfile.open(output / "artemis-source.tar.gz") as archive:
        names = archive.getnames()
        if len(names) != len(set(names)) or any(
            ".." in Path(name).parts or name.startswith("/") or not name.startswith("art3m1s-core/")
            for name in names
        ):
            raise ValueError("ARTEMIS_SOURCE_ARCHIVE_INVALID")
        identity = json.load(archive.extractfile("art3m1s-core/.retrom-source.json"))
        tree_hash = hashlib.sha256(
            json.dumps(identity["rows"], sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode()
        ).hexdigest()
        if identity["commit"] != metadata["commit"] or tree_hash != metadata["sourceTreeSha256"]:
            raise ValueError("ARTEMIS_SOURCE_IDENTITY_MISMATCH")
        for required in (
            "Cargo.lock",
            "RETROM.md",
            "retrom-fork.json",
            "tools/build_retrom_candidate.py",
            "tools/build_retrom_release.py",
        ):
            if "art3m1s-core/" + required not in names:
                raise ValueError("ARTEMIS_REBUILD_INPUT_MISSING: " + required)
    print(
        json.dumps(
            {
                "verified": True,
                "tag": metadata["tag"],
                "commit": metadata["commit"],
                "sourceArchiveSha256": metadata["sourceArchive"]["sha256"],
            }
        )
    )


def main():
    output = Path(sys.argv[1]).resolve()
    if sys.argv[2:] == ["--verify"]:
        verify(output)
        return
    tag = sys.argv[2]
    if git("status", "--porcelain"):
        raise ValueError("ARTEMIS_CLEAN_SOURCE_REQUIRED")
    if not re.fullmatch(TAG_PATTERN, tag):
        raise ValueError("ARTEMIS_RELEASE_TAG_INVALID")
    subprocess.run(["git", "merge-base", "--is-ancestor", BASELINE, "HEAD"], cwd=ROOT, check=True)
    if "--check" not in sys.argv:
        reference = os.environ.get("RETROM_RELEASE_TAG_REF", "refs/tags/" + tag)
        if reference not in ("refs/tags/" + tag, "refs/retrom-release/" + tag):
            raise ValueError("ARTEMIS_RELEASE_TAG_REF_INVALID")
        if git("cat-file", "-t", reference) != "tag" or git("rev-list", "-n", "1", reference) != git("rev-parse", "HEAD"):
            raise ValueError("ARTEMIS_ANNOTATED_TAG_REQUIRED")
        subprocess.run(["git", "merge-base", "--is-ancestor", "HEAD", DEFAULT_BRANCH], cwd=ROOT, check=True)
    sys.argv = [sys.argv[0], str(output)]
    build_candidate()
    candidate = json.loads((output / "retrom-core-candidate.json").read_text())
    (output / "retrom-core-candidate.json").unlink()
    row = lambda name: {"filename": name, "sizeBytes": (output / name).stat().st_size, "sha256": digest(output / name)}
    metadata = {
        "schemaVersion": 1,
        "repository": REPOSITORY,
        "tag": tag,
        "commit": candidate["commit"],
        "adapterAbi": candidate["adapterAbi"],
        "sourceCommits": {"engine": BASELINE},
        "sourceTreeSha256": candidate["sourceTreeSha256"],
        "files": [row(name) for name in ASSETS],
        "sourceArchive": row("artemis-source.tar.gz"),
        "build": {
            "rust": "1.100.0",
            "emscripten": "6.0.9",
            "node": subprocess.check_output(["node", "--version"], text=True).strip().removeprefix("v"),
            "esbuild": "0.25.1",
        },
    }
    (output / "rpg-runtime-release.json").write_text(json.dumps(metadata, sort_keys=True, indent=2) + "\n")
    verify(output)


if __name__ == "__main__":
    main()

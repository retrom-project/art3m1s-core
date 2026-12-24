"""Build the fixed Artemis Web ABI and deterministic corresponding source archive."""
import gzip
import hashlib
import io
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tarfile
import urllib.request
from retrom_licenses import dependency_graph, write_notices

ROOT = Path(__file__).resolve().parents[1]
WASM_ROOT = ROOT / "platform/retrom/wasm"
FONT_COMMIT = "a85815a42757630ce188fdad368c2dfc444d4773"
FONT_SHA = "a3041811a78c361b1de50f953c805e0244951c21c5bd412f7232ef0d899af0da"
FONT_LICENSE_SHA = "1c05c68c34f9708415aada51f17e1b0092d2cea709bf4a94cd38114f9e73d7d9"

EXPORTED_FUNCTIONS = [
    "_artemis_alloc",
    "_artemis_free",
    "_artemis_create",
    "_artemis_destroy",
    "_artemis_last_error_ptr",
    "_artemis_last_error_len",
    "_artemis_stage_width",
    "_artemis_stage_height",
    "_artemis_latest_render_frame_id",
    "_artemis_open_project",
    "_artemis_set_default_font",
    "_artemis_set_text_hook",
    "_artemis_step",
    "_artemis_step_background_autosave",
    "_artemis_poll_event",
    "_artemis_event_domain",
    "_artemis_event_kind",
    "_artemis_event_epoch",
    "_artemis_event_request_id",
    "_artemis_event_requires_reply",
    "_artemis_event_meta_ptr",
    "_artemis_event_meta_len",
    "_artemis_event_blob_ptr",
    "_artemis_event_blob_len",
    "_artemis_submit_reply",
    "_artemis_cancel_io",
    "_artemis_submit_key",
    "_artemis_submit_pointer",
    "_artemis_submit_touch",
    "_artemis_submit_focus_lost",
    "_artemis_submit_window_state",
    "_artemis_submit_playback_status",
    "_artemis_submit_video_frame",
    "_artemis_request_shutdown",
    "_artemis_acquire_frame",
    "_artemis_frame_packet_ptr",
    "_artemis_frame_packet_len",
    "_artemis_copy_frame_texture",
    "_artemis_scratch_texture_ptr",
    "_artemis_release_scratch_texture",
    "_artemis_release_frame",
]


def run(*args, cwd=ROOT, **kwargs):
    return subprocess.run(args, cwd=cwd, check=True, **kwargs)


def git(*args):
    if not (ROOT / ".git").exists():
        identity = json.loads((ROOT / ".retrom-source.json").read_text())
        dirty = identity["dirty"] or source_rows() != identity["rows"]
        return {
            ("branch", "--show-current"): identity["branch"],
            ("rev-parse", "HEAD"): identity["commit"],
            ("status", "--porcelain"): "modified source snapshot" if dirty else "",
        }[args]
    return subprocess.check_output(["git", *args], cwd=ROOT).decode().strip()


def digest(path):
    return hashlib.sha256(path.read_bytes()).hexdigest()


def sources():
    if not (ROOT / ".git").exists():
        return json.loads((ROOT / ".retrom-source.json").read_text())["files"]
    return sorted(set(git("ls-files", "--cached", "--others", "--exclude-standard", "-z").split("\0")) - {""})


def source_rows():
    rows = {} if (ROOT / ".git").exists() else {
        r["path"]: r for r in json.loads((ROOT / ".retrom-source.json").read_text())["rows"]
    }
    for name in sources():
        path = ROOT / name
        if path.is_file():
            rows[name] = {
                "path": name,
                "mode": "100755" if path.stat().st_mode & 0o111 else "100644",
                "sha256": digest(path),
            }
        else:
            rows.pop(name, None)
    return [rows[name] for name in sorted(rows)]


def tree_digest():
    return hashlib.sha256(
        json.dumps(source_rows(), sort_keys=True, separators=(",", ":"), ensure_ascii=False).encode()
    ).hexdigest()


def fetch_verified(url, path, expected):
    path.parent.mkdir(parents=True, exist_ok=True)
    if not path.exists():
        with urllib.request.urlopen(url, timeout=60) as response:
            path.write_bytes(response.read())
    if digest(path) != expected:
        raise ValueError("ARTEMIS_BUILD_INPUT_HASH_MISMATCH:" + path.name)


def build_input(name):
    if name.startswith(("platform/retrom/node_modules/", "platform/retrom/build/", "platform/retrom/wasm/target/", "dist/")):
        return False
    return (
        name.startswith(("src/", "crates/asb-interpreter/", "crates/art3m1s-emote/", "crates/art3m1s-log/",
                         "crates/art3m1s-render/", "platform/retrom/", "tools/", ".github/rpg-runtime/"))
        or name in {"Cargo.toml", "Cargo.lock", "LICENSE", "LICENSE-MPL-2.0", "retrom-fork.json",
                    "RETROM.md", "RETROM-NOTICES.md"}
    )


def archive(output, packages):
    files = [name for name in sources() if build_input(name) and (ROOT / name).is_file()]
    rows = source_rows()
    identity = {
        "files": files,
        "rows": rows,
        "branch": git("branch", "--show-current"),
        "commit": git("rev-parse", "HEAD"),
        "dirty": bool(git("status", "--porcelain")),
    }
    entries = {name: (ROOT / name, None) for name in files}
    entries[".retrom-source.json"] = (None, (json.dumps(identity, sort_keys=True, indent=2) + "\n").encode())
    for package in packages:
        if package["source"] is None:
            continue
        folder = Path(package["manifest_path"]).parent
        for path in sorted(folder.rglob("*")):
            if path.is_file() and not path.is_symlink() and ".git" not in path.parts:
                name = "dependency-sources/" + package["name"] + "-" + package["version"] + "/" + path.relative_to(folder).as_posix()
                entries[name] = (path, None)
    with output.open("wb") as file, gzip.GzipFile(filename="", mode="wb", fileobj=file, mtime=0) as compressed, tarfile.open(fileobj=compressed, mode="w|") as tar:
        for name, (path, content) in sorted(entries.items()):
            content = content if content is not None else path.read_bytes()
            entry = tarfile.TarInfo("art3m1s-core/" + name)
            entry.size = len(content)
            entry.mode = 0o755 if path and path.stat().st_mode & 0o111 else 0o644
            tar.addfile(entry, io.BytesIO(content))


def select_cargo_cmd():
    rust_toolchain = os.environ.get("ARTEMIS_RUST_TOOLCHAIN", "+1.100.0").strip()
    return ("cargo", rust_toolchain) if rust_toolchain else ("cargo",)


def main():
    output = Path(sys.argv[1])
    if not output.is_absolute() or output.is_symlink() or (output.exists() and any(output.iterdir())):
        raise ValueError("ARTEMIS_EMPTY_ABSOLUTE_OUTPUT_REQUIRED")
    if shutil.which("emcc") is None:
        raise ValueError("ARTEMIS_EMCC_NOT_FOUND")
    output.mkdir(parents=True, exist_ok=True)

    run("npm", "ci", "--prefix", "platform/retrom")
    run("npm", "test", "--prefix", "platform/retrom")

    source = tree_digest()
    font_root = ROOT / "dist/retrom-inputs/font"
    font = font_root / "NotoSansSC.ttf"
    font_license = font_root / "OFL.txt"
    fetch_verified(
        f"https://raw.githubusercontent.com/google/fonts/{FONT_COMMIT}/ofl/notosanssc/NotoSansSC%5Bwght%5D.ttf",
        font,
        FONT_SHA,
    )
    fetch_verified(
        f"https://raw.githubusercontent.com/google/fonts/{FONT_COMMIT}/ofl/notosanssc/OFL.txt",
        font_license,
        FONT_LICENSE_SHA,
    )

    cargo_cmd = select_cargo_cmd()
    cargo_home = Path(os.environ.get("CARGO_HOME", str(Path.home() / ".cargo"))).resolve()
    exports_json = json.dumps(EXPORTED_FUNCTIONS, separators=(",", ":"))
    link_args = [
        "-sDEFAULT_TO_CXX=1",
        "-fwasm-exceptions",
        "-sALLOW_MEMORY_GROWTH=1",
        "-sNO_EXIT_RUNTIME=1",
        "-sMODULARIZE=1",
        "-sEXPORT_ES6=1",
        "-sENVIRONMENT=web,worker",
        f"-sEXPORTED_FUNCTIONS={exports_json}",
        '-sEXPORTED_RUNTIME_METHODS=["HEAPU8"]',
    ]
    rustflags = " ".join([
        f"--remap-path-prefix={ROOT}=.",
        f"--remap-path-prefix={cargo_home}=/cargo",
        *(f"-C link-arg={arg}" for arg in link_args),
    ])
    env = dict(
        os.environ,
        SOURCE_DATE_EPOCH="0",
        CXXFLAGS_wasm32_unknown_emscripten=f"-fwasm-exceptions -ffile-prefix-map={ROOT}=. -ffile-prefix-map={cargo_home}=/cargo",
        CFLAGS_wasm32_unknown_emscripten=f"-ffile-prefix-map={ROOT}=. -ffile-prefix-map={cargo_home}=/cargo",
        RUSTFLAGS=rustflags,
    )
    run(
        *cargo_cmd, "build", "--locked", "--release",
        "--target", "wasm32-unknown-emscripten",
        "-j", os.environ.get("ARTEMIS_BUILD_JOBS", "6"),
        cwd=WASM_ROOT,
        env=env,
    )

    build_dir = ROOT / "platform/retrom/build"
    build_dir.mkdir(parents=True, exist_ok=True)
    shutil.copyfile(WASM_ROOT / "target/wasm32-unknown-emscripten/release/artemis-retrom-wasm.js", build_dir / "artemis-retrom-wasm.js")
    shutil.copyfile(WASM_ROOT / "target/wasm32-unknown-emscripten/release/artemis_retrom_wasm.wasm", build_dir / "artemis_retrom_wasm.wasm")

    run("npm", "run", "test:host", "--prefix", "platform/retrom")

    esbuild = str(ROOT / "platform/retrom/node_modules/.bin/esbuild")
    run(
        esbuild,
        "platform/retrom/bridge.mjs",
        "--bundle",
        "--format=esm",
        "--target=es2022",
        "--legal-comments=inline",
        "--minify",
        "--banner:js=/*! art3m1s-core: MPL-2.0; see THIRD-PARTY-NOTICES.md and corresponding source. */",
        f"--outfile={output / 'artemis.mjs'}",
    )
    shutil.copyfile(build_dir / "artemis_retrom_wasm.wasm", output / "artemis.wasm")
    shutil.copyfile(font, output / "font.ttf")
    shutil.copyfile(font_license, output / "FONT-OFL.txt")
    shutil.copyfile(ROOT / "LICENSE-MPL-2.0", output / "LICENSE-MPL-2.0")

    packages = dependency_graph(cargo_cmd)
    write_notices(output / "THIRD-PARTY-NOTICES.md", packages)
    archive(output / "artemis-source.tar.gz", packages)

    if tree_digest() != source:
        raise ValueError("ARTEMIS_SOURCE_CHANGED_DURING_BUILD")

    descriptor = {
        "schemaVersion": 1,
        "kind": "RETROM_CORE_CANDIDATE_V1",
        "coreId": "artemis",
        "repository": "https://github.com/retrom-project/art3m1s-core",
        "branch": git("branch", "--show-current"),
        "commit": git("rev-parse", "HEAD"),
        "dirty": bool(git("status", "--porcelain")),
        "sourceTreeSha256": source,
        "adapterAbi": "artemis-host-v1",
        "files": [
            {"filename": p.name, "sizeBytes": p.stat().st_size, "sha256": digest(p)}
            for p in sorted(output.iterdir())
        ],
    }
    (output / "retrom-core-candidate.json").write_text(json.dumps(descriptor, sort_keys=True, indent=2) + "\n")


if __name__ == "__main__":
    main()

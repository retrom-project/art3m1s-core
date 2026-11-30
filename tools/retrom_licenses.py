"""Collect the locked artemis-retrom-wasm Rust dependency graph and license texts."""
import json
from pathlib import Path
import subprocess

ROOT = Path(__file__).resolve().parents[1]
WASM_MANIFEST = ROOT / "platform/retrom/wasm/Cargo.toml"

FALLBACK_LICENSES = {
    "asb-decrypt": "BSD-3-Clause",
}


def dependency_graph(cargo_cmd=("cargo", "+1.100.0")):
    metadata = json.loads(subprocess.check_output([
        *cargo_cmd, "metadata", "--locked", "--format-version=1",
        "--manifest-path", str(WASM_MANIFEST),
        "--filter-platform", "wasm32-unknown-emscripten"], cwd=ROOT))
    tree = subprocess.check_output([
        *cargo_cmd, "tree", "--locked", "--manifest-path", str(WASM_MANIFEST),
        "--target", "wasm32-unknown-emscripten", "--prefix", "none", "--format", "{p}"], cwd=ROOT).decode()
    selected = {tuple(line.removesuffix(" (*)").split()[:2]) for line in tree.splitlines() if line.strip()}
    return sorted(
        (p for p in metadata["packages"] if (p["name"], "v" + p["version"]) in selected),
        key=lambda p: (p["name"], p["version"]),
    )


def write_notices(output, packages):
    sections = [(ROOT / "RETROM-NOTICES.md").read_text()]
    texts = {}
    sections.append(
        "## Locked browser dependencies (normal and build graph)\n\n"
        "These are selected build inputs, not a claim that host build tools are linked into Wasm.\n"
    )
    for package in packages:
        folder = Path(package["manifest_path"]).parent
        label = package["name"] + " " + package["version"]
        local = package["source"] is None
        license_name = package["license"] or FALLBACK_LICENSES.get(package["name"]) or ("MPL-2.0" if local else None)
        if not license_name:
            raise ValueError("ARTEMIS_LICENSE_UNDECLARED: " + label)
        source = (
            f'https://crates.io/api/v1/crates/{package["name"]}/{package["version"]}/download'
            if (package["source"] or "").startswith("registry+")
            else package["source"] or "this source archive"
        )
        sections.append(f"### {label}\n\nLicense: {license_name}\n\nSource: {source}\n")
        licenses = [
            p for p in folder.rglob("*")
            if p.is_file()
            and p.name.upper().startswith(("LICENSE", "COPYING", "COPYRIGHT", "NOTICE", "UNLICENSE"))
            and not any(part in (".git", "node_modules", "target") for part in p.parts)
        ]
        if package.get("license_file"):
            licenses.append(folder / package["license_file"])
        if not licenses:
            if local or license_name == "MPL-2.0":
                licenses = [ROOT / "LICENSE-MPL-2.0"]
            elif package["name"] == "mlua-sys":
                # mlua-sys shares the MIT license text declared in Cargo.toml with mlua.
                sections.append("License text: MIT (see Cargo.toml / mlua)\n")
            else:
                raise ValueError("ARTEMIS_LICENSE_TEXT_MISSING: " + label)
        for path in sorted(set(licenses)):
            data = path.read_text(errors="replace")
            key = next((k for k, v in texts.items() if v == data), None)
            if key is None:
                key = label + "/" + path.relative_to(folder).as_posix() if path.is_relative_to(folder) else path.name
                texts[key] = data
            sections.append("License text: " + key + "\n")
        if license_name == "MPL-2.0":
            sections.append("Copyright notices are retained in the accompanying complete dependency source.\n")
    for name, data in sorted(texts.items()):
        sections.append(f"## License text: {name}\n\n```text\n{data.rstrip()}\n```\n")
    output.write_text("\n".join(sections))

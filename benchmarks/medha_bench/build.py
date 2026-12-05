"""Build the current workspace as a Linux CLI without changing Rust source."""

from __future__ import annotations

import hashlib
import json
import shutil
import subprocess
import tomllib
from datetime import datetime, timezone
from pathlib import Path

from .config import ROOT, git_revision, linux_binary


def source_digest(repository: Path) -> str:
    digest = hashlib.sha256()
    files = [repository / name for name in ("Cargo.toml", "Cargo.lock", "rust-toolchain.toml")]
    for path in (repository / "crates").rglob("*"):
        if path.is_file() and not set(path.parts) & {"target", ".git", "node_modules", ".medha"}:
            files.append(path)
    for path in sorted(files):
        digest.update(path.relative_to(repository).as_posix().encode() + b"\0")
        digest.update(hashlib.sha256(path.read_bytes()).digest())
    return digest.hexdigest()


def build(platform: str, image: str | None) -> Path:
    if platform not in {"linux/amd64", "linux/arm64"}:
        raise ValueError("platform must be linux/amd64 or linux/arm64")
    repository = ROOT.parent
    with (repository / "rust-toolchain.toml").open("rb") as stream:
        toolchain = tomllib.load(stream)["toolchain"]["channel"]
    setup = [] if image else [
        "apt-get update",
        "apt-get install -y --no-install-recommends libdbus-1-dev pkg-config",
    ]
    image = image or f"rust:{toolchain}-bookworm"
    build_script = "\n".join([
        *setup,
        "if command -v rustup >/dev/null; then",
        "    toolchain=$(rustup default)",
        '    export RUSTUP_TOOLCHAIN="${toolchain%% *}"',
        "fi",
        'exec "$@"',
    ])
    directory = ROOT / ".build" / platform.replace("/", "-")
    directory.mkdir(parents=True, exist_ok=True)
    before = source_digest(repository)
    command = ["docker", "run", "--rm", "--platform", platform,
               "--mount", f"type=bind,source={repository},target=/src,readonly",
               "--mount", f"type=bind,source={directory},target=/build",
               "--workdir", "/src", image, "sh", "-ec", build_script, "medha-build",
               "cargo", "build", "--locked", "--release", "-p", "medha-cli",
               "--target-dir", "/build/target"]
    subprocess.run(command, check=True)
    if source_digest(repository) != before:
        raise ValueError("Rust source changed during build; rerun before freezing a baseline")
    destination = ROOT / "dist" / platform.replace("/", "-")
    destination.mkdir(parents=True, exist_ok=True)
    shutil.copy2(directory / "target/release/medha", destination / "medha")
    # Symbols are never read at run time; without them each upload is a quarter smaller.
    subprocess.run(["docker", "run", "--rm", "--platform", platform,
                    "--mount", f"type=bind,source={destination},target=/out",
                    image, "strip", "/out/medha"], check=True)
    binary = linux_binary(destination / "medha")
    image_info = subprocess.check_output(["docker", "image", "inspect", image,
                                          "--format", "{{.Id}}"], text=True).strip()
    manifest = {**binary, "source_sha256": before, "git_revision": git_revision(repository),
                "git_status": subprocess.check_output(["git", "-C", str(repository),
                                                        "status", "--porcelain"], text=True).splitlines(),
                "image": image, "image_id": image_info, "platform": platform,
                "created_at": datetime.now(timezone.utc).isoformat(), "command": command}
    (destination / "build.json").write_text(json.dumps(manifest, indent=2) + "\n")
    return destination / "medha"

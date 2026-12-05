"""Run Harbor's CLI, building its helper containers for the platform the job forces."""

from __future__ import annotations

import os
import sys


def follow_forced_platform() -> None:
    forced = os.environ.get("DOCKER_DEFAULT_PLATFORM")
    if not forced:
        return
    from harbor.environments.docker import docker

    async def forced_platform() -> str:
        return forced

    # Compose runs every service on the forced platform, so a sidecar built for the daemon's cannot start.
    docker.default_docker_platform = forced_platform


def main() -> None:
    follow_forced_platform()
    from harbor.cli.main import app
    sys.argv[0] = "harbor"
    app()


if __name__ == "__main__":
    main()

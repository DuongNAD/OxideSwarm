# OxideSwarm Container Definitions (`ECO-5`)

This directory provides a multi-stage OCI `Dockerfile`, entrypoint wrapper, and `docker-compose.yml` for running the OxideSwarm `master` and `worker` from verified release archives (`x86_64-unknown-linux-gnu` and `-gpu`).

## Build Images

Builds download the official release archive from GitHub and verify its pinned SHA-256 digest before unpacking:

```bash
# Master image (standard Linux amd64)
docker build --platform linux/amd64 --target master -t oxideswarm:master -f packaging/container/Dockerfile .

# Worker image (standard Linux amd64)
docker build --platform linux/amd64 --target worker -t oxideswarm:worker -f packaging/container/Dockerfile .

# Worker image with gpu-wgpu support (requires Linux amd64 -gpu archive checksum)
docker build --platform linux/amd64 --target worker \
  --build-arg OXIDESWARM_VARIANT=gpu \
  -t oxideswarm:worker-gpu \
  -f packaging/container/Dockerfile .
```

Notes:
- Currently only `linux/amd64` (`x86_64-unknown-linux-gnu`) release archives are published, so pass `--platform linux/amd64` when building on Apple Silicon hosts.
- Pass `--build-arg OXIDESWARM_VERSION=<VER>` together with updated `--build-arg OXIDESWARM_SHA256_LINUX_AMD64=<SHA>` (or run `scripts/update_packaging_checksums.py`) for newer releases.

## Secret Handling (Never Baked Into Images)

No cluster secret or identity key is stored in any image layer. The container runs as unprivileged user `10001:10001` (`oxideswarm`) with `HOME=/var/lib/oxideswarm` and `OXIDESWARM_HOME=/var/lib/oxideswarm/.oxideswarm`.

When `/run/secrets/cluster.secret` is mounted readable and `OXIDESWARM_SECRET_FILE` is not already set, `/usr/local/bin/oxideswarm-entrypoint.sh` sets `OXIDESWARM_SECRET_FILE=/run/secrets/cluster.secret` automatically.

Generate and mount the secret read-only at runtime:

```bash
# Create ./cluster.secret without embedding it in the image
oxideswarm secret generate --out ./cluster.secret
# On Linux hosts, ensure container UID 10001 can read a 0600 file:
chown 10001:10001 ./cluster.secret && chmod 0600 ./cluster.secret
```

Wait-free alternative on Docker Desktop or read-only mounts: initialize a dedicated secret volume owned by `10001:10001`:

```bash
docker volume create oxideswarm-secret
docker run --rm --platform linux/amd64 --user root -v oxideswarm-secret:/secrets \
  --entrypoint /bin/sh oxideswarm:master \
  -c 'chown 10001:10001 /secrets && chmod 0700 /secrets'
docker run --rm --platform linux/amd64 -v oxideswarm-secret:/secrets \
  oxideswarm:master secret generate --out /secrets/cluster.secret
```

Never commit `cluster.secret` or pass secret values via build args (`--build-arg`).

## Running Master and Worker

Using Compose (binds master cluster port on `127.0.0.1:8088`; the dashboard binds container loopback `127.0.0.1:8080` by default — opt in to host access with `--web-ui-addr 0.0.0.0:8080` and `-p 127.0.0.1:8080:8080` per [docker-compose.yml](docker-compose.yml)):

```bash
docker compose -f packaging/container/docker-compose.yml up -d
```

Or on a private Docker bridge network:

```bash
docker network create oxideswarm-net

docker run -d --name oxideswarm-master --platform linux/amd64 \
  --network oxideswarm-net \
  -v oxideswarm-master-state:/var/lib/oxideswarm/state \
  -v oxideswarm-secret:/run/secrets:ro \
  oxideswarm:master

docker run -d --name oxideswarm-worker --platform linux/amd64 \
  --network oxideswarm-net \
  -v oxideswarm-worker-sandboxes:/var/lib/oxideswarm/sandboxes \
  -v oxideswarm-secret:/run/secrets:ro \
  oxideswarm:worker \
  worker --master oxideswarm-master:8088 --name container-w1 --no-portal \
    --sandbox-base-dir /var/lib/oxideswarm/sandboxes --isolation off
```

Verify from another container on the same network:

```bash
docker run --rm --platform linux/amd64 --network oxideswarm-net \
  -v oxideswarm-secret:/run/secrets:ro \
  oxideswarm:master \
  doctor --master oxideswarm-master:8088 --expect-workers 1 --skip-gpu

docker run --rm --platform linux/amd64 --network oxideswarm-net \
  -v oxideswarm-secret:/run/secrets:ro \
  oxideswarm:master \
  submit --master oxideswarm-master:8088 --wait -- echo container_ok
```

## Task Isolation in Containers

The `worker` stage defaults to `--isolation off` because Landlock/user-namespace confinement inside unprivileged OCI containers often fails under default Docker `seccomp` and no-new-privileges policies. Only pass `--isolation fs` or `--isolation fs+net` when running on a Linux host/runtime configuration that explicitly permits Linux 5.13+ Landlock and user namespaces (`docs/reference.md`).

## Updating Checksums for a New Release

```bash
gh release download v<VERSION> -p SHA256SUMS
python3 scripts/update_packaging_checksums.py --version <VERSION> --sums SHA256SUMS
python3 scripts/update_packaging_checksums.py --version <VERSION> --sums SHA256SUMS --check
```

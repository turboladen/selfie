# Testing in containers

`docker-compose.yml` defines two containers for running the test suite on Linux: `debian` (Debian
12, glibc) and `alpine` (Alpine, musl). You need Docker with the Compose plugin. Run every command
on this page from the repository root.

The repository is mounted at `/workspace` in both containers. Each container has its own build
directory, `target/debian` or `target/alpine` on the host, and its own cargo cache volume.

## Start the containers

```bash
docker compose up -d
```

This builds any image that is missing and starts both containers.

## Run the tests

```bash
docker compose exec -T debian cargo test --all
docker compose exec -T alpine cargo test --all
```

## Work inside a container

```bash
docker compose exec debian bash
docker compose exec alpine bash
```

`selfie` run inside a container reads the container user's home directory, not yours. Commands that
need a config file or a package directory need them created in the container first.

## Troubleshoot

```bash
docker compose ps             # Container status
docker compose logs debian    # One container's output
```

Each image installs the stable Rust toolchain that is current when the image is built. If the build
reports that the toolchain is too old, rebuild the images and recreate the containers:

```bash
docker compose build --no-cache
docker compose up -d
```

## Clean up

```bash
docker compose down -v
```

This removes the containers and the cargo cache volumes. Add `--rmi all` to remove the images too.
The build output stays in `target/debian` and `target/alpine` until you delete those directories.

# Docker

Fiber release tags publish official container images to Docker Hub at `nervos/fiber` and mirror the same tags to GHCR at `ghcr.io/nervosnetwork/fiber`. Release tags are published as image tags with the same version, and stable releases also update the `latest` tag.

## Build locally

This directory is the [Fiber Docker setup](https://github.com/nervosnetwork/fiber/tree/v0.10.1/docker), adapted so it can build from the Twine repo. Twine does not contain the `fnn` source, so the image checks out [nervosnetwork/fiber](https://github.com/nervosnetwork/fiber) `v0.10.1` and compiles `fiber-bin` and `fnn-cli` the same way upstream does. Config templates are copied from that checkout (`config/testnet`, `config/mainnet`).

`v0.10.1` uses Rust `1.95.0`. That is the Fiber version a Twine host runs. Override the git ref with `FIBER_REF` (branch or tag). Host setup is [DEPLOY.md](../DEPLOY.md).

```bash
docker build -f docker/Dockerfile -t fiber:local .
# docker build -f docker/Dockerfile --build-arg FIBER_REF=develop -t fiber:local .
```

To build the Twine coordinator daemon image (`twine-daemon`):

```bash
docker build -f docker/Dockerfile.daemon -t twine-daemon:local .
```

## Run the published image

The node's CKB wallet, the two passwords, and how the daemon reaches RPC are in [DEPLOY.md](../DEPLOY.md#ckb-key). Use `nervos/fiber:0.10.1` with this daemon. The key file is 64 hex characters with no `0x` prefix.

```bash
mkdir -p ./fiber-node/ckb
# Create or export the CKB wallet into ./fiber-node/ckb/key before starting the node.

docker run --rm -it \
  --name fiber-node \
  -e FIBER_SECRET_KEY_PASSWORD='YOUR_PASSWORD' \
  -e RUST_LOG='info' \
  -v "$(pwd)/fiber-node:/fiber" \
  -p 8230:8230 \
  nervos/fiber:<release-tag>
```

If you prefer GHCR, replace the image reference with `ghcr.io/nervosnetwork/fiber:<release-tag>`.

On first start, the image copies the bundled testnet config to `/fiber/config.yml` if the file does not already exist. To bootstrap from the bundled mainnet config instead, set `FIBER_CONFIG_TEMPLATE=/usr/local/share/fiber/config/mainnet/config.yml`.

The image also includes `fnn-cli` for administration tasks.

The RPC service listens on `127.0.0.1:8227` in the bundled image configs. Twine moves that bind to `8229` and publishes `127.0.0.1:8229`, so Fiber Studio can keep `8227`. Publishing the port is not enough by itself: `rpc.listening_addr` in the mounted config has to match. See [DEPLOY.md](../DEPLOY.md#fiber-node).

## Use `fnn-cli` with Docker

If the node is already running in a container, the simplest way to use `fnn-cli` is to execute it inside the same container so it can talk to the node's RPC endpoint (`127.0.0.1:8229` after the [host setup](../DEPLOY.md#fiber-node)):

```bash
docker exec -it fiber-node fnn-cli info
docker exec -it fiber-node fnn-cli channel list_channels
docker exec -it fiber-node fnn-cli payment list_payments
```

For interactive mode:

```bash
docker exec -it fiber-node fnn-cli
```

If you enabled RPC authentication, pass the token the same way as on bare metal:

```bash
docker exec -it fiber-node fnn-cli --auth-token 'YOUR_TOKEN' info
```

The full CLI reference is in the Fiber repo: [crates/fiber-cli/README.md](https://github.com/nervosnetwork/fiber/blob/develop/crates/fiber-cli/README.md).

## Migrate data with Docker

When upgrading between versions that require a storage migration, stop the node container first and back up the mounted data directory.

Current releases run the unified migration system when `fnn` opens the store. If the existing database predates the unified migration epoch, upgrade it with the v0.8.x `fnn-migrate` binary before starting a current image:

```bash
docker run --rm -it \
  -v "$(pwd)/fiber-node:/fiber" \
  nervos/fiber:<v0.8.x-release-tag> \
  fnn-migrate -d /fiber
```

After the legacy migration finishes, start the new image version again with the same bind mount.
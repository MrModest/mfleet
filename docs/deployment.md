# Deploy a gateway with Docker

This page runs the [gateway](cli.md#gateway) in a container behind [Caddy](https://caddyserver.com/), which terminates TLS. [cli.md](cli.md#gateway) describes the gateway itself, and [ADR 0003](adr/0003-gateway.md) explains its design. No image is published, so you build it from this repository.

## The image

The [Dockerfile](../Dockerfile) builds a release binary and puts it in a small Debian image with `sops` and CA certificates. It supports amd64 and arm64. The container runs as the user `mfleet` with UID and GID 10001, unless you [choose another user](#run-as-another-user). By default it runs:

```sh
mfleet service gateway start --listen 0.0.0.0:8437
```

The image sets the directories, so every mfleet command in the container uses the same ones:

| Path in the container | Contents | Mount |
| --- | --- | --- |
| `/etc/mfleet` | `connectors/`, `clients.yml`, `secrets.sops.yml` | Your config directory, read-only |
| `/var/lib/mfleet` | OAuth logins, access grants, stdio server logs | A volume that you keep |
| `/var/cache/mfleet` | Cached tool lists | A volume that is safe to delete |

[Files and folders](files_structure.md) lists the files in each of them. The age key goes wherever `SOPS_AGE_KEY_FILE` points, which is `/run/secrets/age_key` in the example below.

## Files on the server

Put everything in one directory:

```text
mfleet-gateway
├── compose.yml
├── Caddyfile
├── age-key.txt               age private key
├── config
│   ├── clients.yml
│   ├── secrets.sops.yml      needed for secrets and OAuth logins
│   └── connectors
│       └── <connector>.yml
└── src                       a clone of this repository
```

```sh
mkdir -p mfleet-gateway/config/connectors
cd mfleet-gateway
git clone https://github.com/MrModest/mfleet.git src
age-keygen -o age-key.txt
```

Encrypt `config/secrets.sops.yml` for the public key that `age-keygen` prints and for a key of your own, so that you can edit the file without the server's key:

```sh
sops --age <server public key>,<your public key> config/secrets.sops.yml
```

The container user must be able to read the config and the key. Docker mounts the key file with the owner and mode it has on the server, so give it to UID 10001:

```sh
chmod -R a+rX config
sudo chown 10001:10001 age-key.txt
sudo chmod 400 age-key.txt
```

`secrets.sops.yml` is encrypted and `clients.yml` holds only token hashes. If a connector file contains a literal credential, move it to `secrets.sops.yml` and use a `${secret:...}` reference.

## Compose file

```yaml
# compose.yml
services:
  gateway:
    build: ./src
    image: mfleet-gateway
    command:
      - service
      - gateway
      - start
      - --listen=0.0.0.0:8437
      - --trusted-proxy=172.30.84.2
    environment:
      SOPS_AGE_KEY_FILE: /run/secrets/age_key
    secrets:
      - age_key
    volumes:
      - ./config:/etc/mfleet:ro
      - state:/var/lib/mfleet
      - cache:/var/cache/mfleet
    stop_grace_period: 30s
    restart: unless-stopped

  caddy:
    image: caddy:2.11.9-alpine@sha256:003a97808e781aa9f7e75cc2f43d34d461099031faf5e20faefb9f61126836f0
    ports:
      - "0.0.0.0:80:80"
      - "0.0.0.0:443:443"
    volumes:
      - ./Caddyfile:/etc/caddy/Caddyfile:ro
      - caddy_data:/data
      - caddy_config:/config
    networks:
      default:
        ipv4_address: 172.30.84.2
    restart: unless-stopped

networks:
  default:
    ipam:
      config:
        - subnet: 172.30.84.0/24
          gateway: 172.30.84.1
          # Other containers get addresses from here, so none takes Caddy's.
          ip_range: 172.30.84.128/25

volumes:
  state:
  cache:
  caddy_data:
  caddy_config:

secrets:
  age_key:
    file: ./age-key.txt
```

```caddyfile
# Caddyfile
{
	servers {
		timeouts {
			read_header 10s
		}
	}
}

mfleet.example.com {
	request_body {
		max_size 16MiB
	}
	reverse_proxy gateway:8437
}
```

Replace `mfleet.example.com` with your domain. Caddy gets a certificate for it from a public CA, which needs ports 80 and 443 reachable from the internet. To use your own certificate, mount it and add `tls <certificate file> <key file>` to the site block.

Start the gateway:

```sh
docker compose up -d --build
docker compose logs gateway
```

The log says that every request will be rejected until `clients.yml` exists. Edits to connector files, secrets and `clients.yml` apply to the next request. That is why the example mounts the config directory and not single files: many editors replace a file when they save it, and a container with a single-file mount keeps the old one.

### State

The gateway cannot save OAuth logins and access grants without a writable state directory. New named volumes take over the ownership that the image sets. If you mount a host directory instead, make the container's user its owner.

Keep the `state` volume when you replace the container. `docker compose down` keeps it, and `docker compose down -v` deletes it along with every login. Do not share or sync it between hosts, because OAuth servers may replace the refresh token on each use, and a second copy would then stop working. Deleting `cache` loses nothing.

### Run as another user

The container can run as any user, for example an existing `apps` user on the server that runs all your containers. It never needs root. That user must own the age key and the directories that mfleet writes to, so use host directories instead of the `state` and `cache` volumes. New named volumes belong to UID 10001, and another user cannot write to them.

Run this next to `compose.yml`:

```sh
mkdir -p state cache
sudo chown "$(id -u apps):$(id -g apps)" state cache age-key.txt
sudo chmod 700 state cache
sudo chmod 400 age-key.txt
printf 'MFLEET_UID=%s\nMFLEET_GID=%s\n' "$(id -u apps)" "$(id -g apps)" >> .env
```

Compose reads `.env` from the same directory. Create `state` and `cache` before the first start, because Docker creates missing ones as root. Then change the gateway service:

```yaml
    user: "${MFLEET_UID:?}:${MFLEET_GID:?}"
    working_dir: /tmp
    environment:
      HOME: /tmp
      SOPS_AGE_KEY_FILE: /run/secrets/age_key
    volumes:
      - ./config:/etc/mfleet:ro
      - ./state:/var/lib/mfleet
      - ./cache:/var/cache/mfleet
```

Remove `state` and `cache` from the `volumes` list at the end of the file. The home directory in the image belongs to UID 10001, so `HOME` and `working_dir` point to `/tmp`. Only stdio connectors use them, and what they write there is lost when the container is replaced.

`docker compose exec` uses the same user, so the other commands on this page stay the same. Logins and grants in an existing `state` volume do not move to the new directory by themselves. Log in again, or copy the files and give them to the new user.

### The client's address

To the gateway, every connection comes from Caddy. `--trusted-proxy` makes it take the client's address from the `X-Forwarded-For` header that Caddy sets, and `allowed_ips` in `clients.yml` is checked against that address. Without the flag, only Caddy's address would ever match.

Trust Caddy's address alone, not the whole network, or any container in it could claim to be any client. The option takes an address and not a service name, so the example gives Caddy a fixed one. If `172.30.84.0/24` is already in use, change every `172.30.84` address in the file. If the containers already exist, apply the change with `docker compose up -d --force-recreate`, because otherwise Caddy loses its fixed address.

Do not publish port 8437. It is plain HTTP, and a client that used it would send its token unencrypted.

Docker does not always pass on the client's address:

- An IPv6 connection to a network that has only IPv4, as here, reaches Caddy from the network's own gateway address, `172.30.84.1`. The example publishes ports on `0.0.0.0` to accept only IPv4. If you want IPv6, enable it on the network too.
- A client that connects from the server itself through `127.0.0.1` also appears as `172.30.84.1`.
- Rootless Docker may need [extra configuration](https://docs.docker.com/engine/security/rootless/troubleshoot/#docker-run--p-does-not-propagate-source-ip-addresses).

Do not add `172.30.84.1` to `allowed_ips` to get around this on a server that others can reach. The gateway's log names the address it saw when it rejects one:

```
2026-12-29T10:00:05.000Z client="laptop" peer=172.30.84.2 outcome=rejected reason="address 192.0.2.99 is not in allowed_ips" duration_ms=0
```

### If you use another proxy

The gateway leaves these to the proxy:

| Requirement | In Caddy |
| --- | --- |
| Allow responses that take up to 180 seconds | No limit by default |
| Allow request bodies of 16 MiB | No limit by default; `max_size` refuses larger ones |
| Cut off clients that send their headers slowly | `read_header`, 1 minute by default |
| Drop an `X-Forwarded-For` header sent by the client | The default, as long as `trusted_proxies` is not set |

### Stopping

mfleet stops within about 20 seconds: up to 10 for open requests, then up to 10 for running connectors to end their processes. Docker kills a container after 10 seconds by default, so `stop_grace_period` has to be longer than 20. With plain `docker`, use `docker run --stop-timeout 30`.

## Add a client

1. Generate a token on the server:

   ```sh
   docker compose exec gateway mfleet service gateway token generate laptop
   ```

2. Add the printed entry to `config/clients.yml` and replace the example address with the one that the client connects from. mfleet saves neither the token nor the entry.
3. On the client host, put the token in `secrets.sops.yml` under `gateway:` → `token:`, and create `config.yml` and a file for each connector as in [Set up a client](cli.md#set-up-a-client).
4. Try it with `mfleet connector show <connector>` on the client.

To revoke a client, remove its entry.

If the certificate comes from a private CA, the client must trust that CA. On Linux you can install it in the system trust store, or set `SSL_CERT_FILE` to a PEM file for mfleet alone. That file replaces the system's CAs, so include any others that the host's connectors need.

## Log in to an OAuth connector

A login runs on the gateway host, which means in the container:

```sh
docker compose exec gateway mfleet connector login account
```

There is no browser in the container, so:

1. Open the printed URL in a browser on any machine and sign in.
2. The browser ends up on an address that starts with `http://127.0.0.1:` and cannot load it. That is expected.
3. Copy the whole address from the address bar, paste it into the terminal and press Enter. You have 5 minutes.

The login is saved in the state directory. It needs `secrets.sops.yml` to exist and to be encrypted with an age key, even if the connector uses no secret.

Grants for connectors with `require_access_token: true` are also made in the container, with `docker compose exec gateway mfleet connector access <connector>`.

## Stdio connectors

A stdio connector runs inside the gateway container, so its program has to be there. Extend the image, for example with Node.js and an MCP server from npm:

```dockerfile
# custom/Dockerfile
FROM node:24-trixie-slim AS node

FROM mfleet-gateway
USER root
COPY --from=node /usr/local/ /usr/local/
RUN npm install -g @modelcontextprotocol/server-everything@2.5.1
USER mfleet
```

```yaml
# config/connectors/everything.yml
type: mcp
command: mcp-server-everything
```

Save the Dockerfile in a directory of its own, `custom`. Build the base image under its own name, and point the gateway service at the new one:

```yaml
    build: ./custom
    image: mfleet-gateway-custom
```

```sh
docker build -t mfleet-gateway ./src
docker compose up -d --build
```

Switch back to `USER mfleet` at the end. These processes run as the same user as mfleet and inherit its environment, so they can read the age key and the state. Install only servers that you trust with the gateway's credentials. Files that they write outside a volume are lost when the container is replaced.

## Logs

The gateway writes its log to stderr, one line per request, so Docker keeps it:

```sh
docker compose logs -f gateway
```

The stderr of stdio connectors goes to files in the state directory instead:

```sh
docker compose exec gateway tail /var/lib/mfleet/logs/everything.log
```

Docker's default log driver does not limit the size of its files. See [Configure logging drivers](https://docs.docker.com/engine/logging/configure/) to rotate them.

## Update

```sh
git -C src pull
docker compose up -d --build
```

If you extended the image, run `docker build -t mfleet-gateway ./src` before the second command. Config and state stay in place. Calls that are running when the container is replaced fail, and their tools may already have run.

The Dockerfile pins its base images and sops, so security updates for them arrive with changes to this repository. The CA certificates and tini come from Debian when the image is built. To fetch them again, run `docker compose build --no-cache gateway`, or `docker build --no-cache` for the base of an extended image.

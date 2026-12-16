# Run OpenFlows with the Console from a release

This runs one OpenFlows release, with its Console, on one machine. It is the
operator path: you sign in with your own GitHub App and create organizations in
the Console. The default `setup.sh` install is a different path. It needs no
Coder licence and has no Console.

Status: the Console, sign-in and organizations are covered here. Creating
tenants from a release kit is not tested yet; check the release notes of the
release you use.

## What you need

- Docker with Compose v2, `curl`, `openssl` and `python3`.
- A GitHub account that can register a GitHub App.
- A Coder Premium licence (a trial works). Every OpenFlows organization is its
  own Coder organization, which Coder allows only with Premium. Without it,
  creating an organization fails with `CODER_ORG_FAILED`.
- A setup kit from a release made after the Console path was added. Older kits
  do not contain these files.

## 1. Choose the version and download its kit

The version you pick decides everything: the Manager image, and the Console tag
the release pinned. You never choose the Console version separately.

```sh
VERSION=1.10.0   # the release you want
mkdir openflows && cd openflows
curl -fsSLO "https://github.com/The-AgenticFlow/openflows/releases/download/openflows-${VERSION}/openflows-${VERSION}-setup.tar.gz"
tar -xzf "openflows-${VERSION}-setup.tar.gz" --strip-components=1
cat RELEASE_VERSION CONSOLE_VERSION
```

`RELEASE_VERSION` is the OpenFlows release. `CONSOLE_VERSION` is the Console
image tag it pins (`develop` until the Console repository publishes versions).

## 2. Register the GitHub App

In GitHub, Settings, Developer settings, GitHub Apps, New GitHub App. For a
local run on `http://localhost:3000` (the Console):

| Setting | Value |
| --- | --- |
| Callback URLs | `http://localhost:3000/auth/github/callback`, `http://localhost:3000/api/v1/github/oauth/callback`, `http://localhost:7080/api/v2/users/oauth2/github/callback` |
| Setup URL | `http://localhost:3000/api/v1/github/setup` |
| Webhook | off for a local run |

Use port 3000, not 3002: the Console forwards `/auth` and `/api/v1` to the
Manager. Note the App ID, the slug and the client ID, create a client secret,
and generate a private key (Credentials).

## 3. Configure

```sh
cp .env.openflows.example .env.openflows
chmod 600 .env.openflows
```

Edit `.env.openflows`: set `OPENFLOWS_PUBLIC_URL=http://localhost:3000`,
`CODER_URL` and `CODER_ACCESS_URL` to `http://localhost:7080`, the database
passwords, the GitHub App ID, slug and client ID, and
`OPENFLOWS_RELEASE_NAME` (any new name, see "Switch versions"). For
plain `http://localhost` also add `OPENFLOWS_AUTH_ALLOW_LOOPBACK=true`.

Also set `OPENFLOWS_WORKSPACE_IMAGE_DIGEST` to the workspace image digest of your
release. It is listed under "Docker images" in the release notes. The example file
holds a placeholder, and `up.sh` stops with a message if it is not a real digest
(`sha256:` and 64 hexadecimal characters). If you give the Manager a release manifest
instead (`OPENFLOWS_WORKSPACE_RUNTIME_MANIFEST`), leave the digest empty.

Note the address in `OPENFLOWS_CODER_BOOTSTRAP_EMAIL`. Setup creates the first Coder
administrator with it (step 5).

Create the secret files exactly as in
`docs/implementation/centralized-deployment/operator-local-runbook.md`, step 2
(`.openflows/secrets/` with `coder-hook-secret`, `github-client-secret`,
`github-app-private-key`, `github-webhook-secret`,
`coder-github-client-secret`). Never paste these into a chat or a ticket.

## 4. Start

```sh
./scripts/up.sh
```

In a kit it pulls the release's Manager image (and saves its name in
`.env.openflows`, so the Compose commands you run later use the same one) and the
pinned Console tag. On the first start it also runs the one-time Manager `setup` and
`doctor` for you, because the Manager cannot start before setup has created its keys.
If either fails, fix the error it prints and run `./scripts/up.sh` again: it repeats
both until they pass once (it records that in `.openflows/secrets/.up-setup-complete`).
It then starts Coder, the databases, Redis, the relay, the Manager and the Console,
waits until they answer, and prints the versions that are running:

```text
OpenFlows versions
  Setup kit        release 1.10.0
  Manager          ghcr.io/the-agenticflow/openflows-manager:1.10.0 (f6b611719bf6)
  Console          ghcr.io/the-agenticflow/openflows-console:1.4.0 (99828c64ab78)
  Coder            v2.37.3+3a24816, image ghcr.io/coder/coder:v2.37.3 (a48f82c2c437)
  Template release 2026.12.04-test1
  Workspace image  from the release manifest
```

To run setup or the checks yourself later:

```sh
docker compose --env-file .env.openflows -f deployment.compose.yml run --rm manager doctor
```

## 5. Add the licence and use the Console

1. Sign in to Coder at `http://localhost:7080` as the address you set in
   `OPENFLOWS_CODER_BOOTSTRAP_EMAIL` (`platform-admin@example.com` in the example
   file). The password is in `.openflows/secrets/coder-bootstrap-password`.
2. Open Deployment, Licenses, Add license, and add your key.
3. Open the Console at `http://localhost:3000`, sign in with GitHub, and create
   an organization.

## Check what is running

```sh
./scripts/versions.sh
```

It reads the running containers, so it shows what is really running, not what
the files say.

## Switch versions

Your settings (`.env.openflows`) and secrets (`.openflows/`) are not part of the
kit, so a new kit can be extracted over the same folder.

```sh
NEW=1.10.1
curl -fsSLO "https://github.com/The-AgenticFlow/openflows/releases/download/openflows-${NEW}/openflows-${NEW}-setup.tar.gz"
tar -xzf "openflows-${NEW}-setup.tar.gz" --strip-components=1
sed -i.bak "s/^OPENFLOWS_RELEASE_NAME=.*/OPENFLOWS_RELEASE_NAME=$(date +%F)-${NEW}/" .env.openflows && rm .env.openflows.bak
./scripts/up.sh
./scripts/versions.sh
```

- **Change `OPENFLOWS_RELEASE_NAME` every time the version changes.** A stored
  release is immutable. With the old name and new contents the Manager stops
  with "differs from the immutable release already stored".
- **Do not change `OPENFLOWS_PUBLIC_URL` or `CODER_URL`.** Setup saves them, and
  `doctor` stops with "deployment URLs differ from saved setup state".
- **Going back is not tested.** For a clean slate on a test machine, remove the
  stack and its data, and the setup state it saved in `.openflows/secrets/`,
  then start again from step 3:

  ```sh
  docker compose --env-file .env.openflows -f deployment.compose.yml down -v
  rm -f .openflows/secrets/{deployment.json,coder-operator-token,coder-oauth-client-secret,coder-bootstrap-password,.up-setup-complete}
  ```

  `down -v` deletes Coder's database, but those files describe the old Coder.
  Left in place, `up.sh` skips setup and the Manager rejects the new Coder.
  Your own secrets (the hook secret, the GitHub App key and client secret) stay.
- **Try a different Console only.** Set `CONSOLE_IMAGE_TAG=<tag>` in
  `.env.openflows` and run `./scripts/up.sh --pull`. This is for testing; a
  release is tested with the Console it pins.

## Stop and clean up

```sh
docker compose --env-file .env.openflows -f deployment.compose.yml down       # keep data
docker compose --env-file .env.openflows -f deployment.compose.yml down -v    # also delete data (see "Switch versions" for the saved setup state)
```

## Common errors

| Message | Cause and fix |
| --- | --- |
| `public origin requires HTTPS; HTTP requires explicit loopback development` | Add `OPENFLOWS_AUTH_ALLOW_LOOPBACK=true` for `http://localhost`. |
| `Multiple Organizations is a Premium feature` | Add a Coder Premium licence (step 5). |
| `differs from the immutable release already stored` | Use a new `OPENFLOWS_RELEASE_NAME`. |
| `OPENFLOWS_WORKSPACE_IMAGE_DIGEST ... is not a real digest` | Set the digest from the release notes (step 3). |
| `deployment URLs differ from saved setup state` | Put the URL back, or start from a clean install. |
| `redirect_uri is not associated with this application` | Add the missing callback URL to the GitHub App. |
| `Bind for 127.0.0.1:3000 failed: port is already allocated` | Something else uses port 3000. Stop it first. |

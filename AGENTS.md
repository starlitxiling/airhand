# Fork Maintenance Notes

## macOS Local Build & Stable Code Signing

Always build and deploy macOS `Airhand.app` with `./scripts/build-macos-signed.sh` instead of raw ad-hoc `tauri build` alone, so the bundle is signed with the persistent local `Airhand Local Dev` certificate (`designated => identifier "app.airhand.client" and certificate leaf = H"..."`) and macOS TCC permissions (Screen Recording & Accessibility) remain valid across rebuilds.

```bash
# Build + sign with stable local certificate + deploy to local /Applications/Airhand.app
./scripts/build-macos-signed.sh --deploy

# Also deploy to a second Mac over SSH (e.g. mac-xiling)
./scripts/build-macos-signed.sh --deploy --deploy-ssh mac-xiling

# Re-sign and deploy an already-built bundle without recompiling
./scripts/build-macos-signed.sh --sign-only --deploy
```

- Local signing keychain default: `~/Library/Keychains/airhand-codesign.keychain-db` (override via `AIRHAND_CODESIGN_KEYCHAIN`).
- Local keychain password file default: `~/.config/airhand-codesign/pass` (`chmod 600`, never commit to Git; override via `AIRHAND_CODESIGN_PASS_FILE`).
- Signing identity default: `Airhand Local Dev` (override via `AIRHAND_SIGNING_IDENTITY`). If unavailable on another machine, the script falls back to ad-hoc `-`.
- Local personal helper mirror: `~/.config/airhand-codesign/build-and-deploy.sh`.

## Remotes

- `origin`: personal fork (`https://github.com/starlitxiling/airhand.git`)
- `upstream`: upstream repository (`https://github.com/sqlpxc/airhand.git`)

## GitHub Actions CI & Releases

`.github/workflows/build.yml` builds desktop packages for Windows x86_64 (`Airhand_*_x64-setup.exe`) and macOS arm64 (`.dmg` and `.app.tar.gz`) in parallel:

- **Tag push (`v*`)**: runs frontend tests (`npm test`), builds both platforms, uploads artifacts (`airhand-windows-x64`, `airhand-macos-arm64`), and publishes a GitHub Release attaching `.exe`, `.dmg`, and `.app.tar.gz`.
- **Manual run (`workflow_dispatch`)**: builds and uploads both artifacts; set `create_release: true` (with optional `release_tag`) to also publish a GitHub Release.

### Repository Secrets (Optional — Never Commit to Git)

Because `origin` is a public fork, configure relay and signing values only via GitHub Repository Secrets (`Settings → Secrets and variables → Actions`):

| Secret | Purpose | When omitted |
|---|---|---|
| `AIRHAND_SERVER` | Built-in default relay `host:port` (UDP) | Unset during build; keeps default `127.0.0.1:4433` |
| `AIRHAND_SERVER_FP` | Relay TLS SHA-256 certificate fingerprint (64 hex chars) | Unset during build; uses TOFU (`[server_trust]`) on first connection |
| `MACOS_CERT_P12_BASE64` | Base64-encoded `.p12` of the persistent macOS signing identity | Keeps ad-hoc (`-`) signature |
| `MACOS_CERT_P12_PASSWORD` | Password protecting `MACOS_CERT_P12_BASE64` (required if cert is set) | Keeps ad-hoc (`-`) signature |
| `MACOS_SIGNING_IDENTITY` | Code signing identity name in the `.p12` | Defaults to `Airhand Local Dev` |

To export the local macOS `Airhand Local Dev` identity and upload the macOS signing secrets safely (temp `.p12` files are overwritten and deleted on exit):

```bash
# Recommended: upload directly via GitHub CLI without printing secrets
./scripts/export-macos-cert-for-ci.sh --upload

# Or run interactively / print for manual entry
./scripts/export-macos-cert-for-ci.sh
```

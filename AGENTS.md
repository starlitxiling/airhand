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

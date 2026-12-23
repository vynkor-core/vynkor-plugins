# Releasing plugins (FND-06)

CI builds, the maintainer signs. The signing key is never in GitHub.

## Normal release

1. Bump `plugins/<slug>/plugin.json` (and the code manifest), merge to
   `develop`.
2. Build in CI, unsigned:
   - one plugin: `git tag <slug>-v<version> && git push origin <slug>-v<version>`
   - several: `gh workflow run release.yml -f plugins="a b"`; all: no input

   The run starts from the live `registry.json`, adds the new versions with
   empty signatures and keeps `registry.json`, `release-info.json` and
   `dist/` as the artifact `release-<run id>` (14 days).
3. On the maintainer machine, in a clean checkout of `origin/develop` with
   `.env` (R2 upload credentials):

   ```sh
   scripts/sign-and-publish.sh --run <run id> --dry-run   # optional
   scripts/sign-and-publish.sh --run <run id>
   ```

   It downloads the artifact, fetches the live registry, and refuses the
   build when any live entry changed or went missing, a new entry is
   already signed, a zip does not match its sha256, or the key is not
   pinned (`scripts/sign-release.py`). Then it signs the new entries with
   the seed decrypted by gpg (piped, never on disk), uploads to R2
   (`publish-r2.sh`, which re-checks every served archive) and opens the
   registry PR.
4. Merge the registry PR. Run `scripts/store-smoke.sh <slug>...`.

A local build (the `vynkor-release:2204` image, `scripts/release-all.sh`
without a key) goes through the same signer:
`scripts/sign-and-publish.sh --dir <dir with registry.json and dist/>`.

## The key

- `~/.sign/vynkor_sign.gpg`: the Ed25519 seed (64 hex), gpg-symmetric
  (AES256). Override with `VYNKOR_SIGNING_KEY_GPG`.
- gpg asks for the passphrase; `VYNKOR_SIGN_PASSFILE=<file>` for
  unattended runs.
- The public half is pinned in vynkor-manager `src/source.rs`,
  `scripts/resign.py`, `scripts/sign-release.py` and `scripts/package.sh`.

## Key rotation

vynm trusts every key listed in a source's `public_key` (comma-separated)
or `public_keys:` and accepts an entry signed by any of them. Rotation:

1. Make the new seed, encrypt it like the old one.
2. Release vynm with both keys in `official_source()`. Wait for it to
   spread (old vynm builds only know the old key).
3. Re-sign the whole store with the new key:

   ```sh
   mkdir store && curl -fsS "$PUBLIC_BASE_URL/registry.json" -o store/registry.json
   gpg -d new.gpg | PINNED_PUBKEYS=<new> VYNKOR_SIGNING_KEY_FILE=/dev/stdin \
       scripts/resign.py --root store --fetch "$PUBLIC_BASE_URL"
   PINNED_PUBKEYS=<new> scripts/resign.py --root store --check
   ```

   then publish `store/` (copy it over `registry.json` and `dist/`, run
   `publish-r2.sh`) and PR the registry.
4. Release vynm with only the new key: this revokes the old one. Update
   the pins in the scripts.

Revocation lives in the client on purpose: `registry.json` is not signed
as a whole, so a revocation list in it could be stripped by whoever
serves it. A leaked key is revoked by steps 2–4 done at once (vynm with
the new key only), which leaves older vynm builds unable to install
until they update.

Rehearsed on 2026-12-08 against a local HTTP store with two test keys:
publish with A, client trusting A then A+B, re-sign with B, client
trusting B only installs; the same client refuses the A-signed registry.

## Lessons

- **"Bad session key" means a wrong passphrase.** It is followed by "the
  seed must be 32 bytes, got 0", because the signer reads an empty pipe.
  Signing comes before the upload, so nothing was published: run the
  command again. For a passphrase kept in a file, set
  `VYNKOR_SIGN_PASSFILE`.
- **Keep the passphrase in a password manager,** and check that it opens the
  key before deleting any other copy:
  `gpgconf --kill gpg-agent; gpg -d ~/.sign/vynkor_sign.gpg >/dev/null && echo OK`.
- **Check the build before signing.** Compare the artifact's `registry.json`
  with the live one: only the released versions may be new. Afterwards,
  download the archives back, compare their sha256 and run
  `scripts/store-smoke.sh <slug>...`.
- **Release from a separate worktree.** `sign-and-publish.sh` overwrites
  `registry.json` and `dist/`. `.env` is not in git: link it into the
  worktree, and remove the link before removing the worktree.
- **Watch provider shutdown dates.** Cloud model ids are defaults in our
  code, so a retired model breaks installs that never set one. 2027-01-06:
  OpenAI speech (removed in tts 0.1.5 and speech 0.2.4). 2027-02-26: OpenAI
  `whisper-1` and the `gpt-4o` transcribe models (default changed in stt
  0.2.4 and speech 0.2.3).
- **Dependabot cannot do coupled or breaking bumps.** `hkdf`, `hmac` and
  `sha2` move together; `mail-parser` 1.0 and `rumqttc` 0.25 need code
  changes. Closed on 2026-12-23, to be done by hand.

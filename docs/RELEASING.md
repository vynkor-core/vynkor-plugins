# Releasing plugins (FND-06)

GitHub builds, signs and publishes. The key can also stay on one machine: see
"By hand".

## Normal release

1. Bump `plugins/<slug>/plugin.json` (and the code manifest), merge to
   `develop`.
2. `gh workflow run release.yml -f plugins="a b"`; all: no input.

   The first job starts from the live `registry.json`, adds the new versions
   with empty signatures and keeps `registry.json`, `release-info.json` and
   `dist/` as the artifact `release-<run id>` (14 days). The second one runs
   `scripts/sign-and-publish.sh`: it fetches the live registry and refuses the
   build when any live entry changed or went missing, a new entry is already
   signed, a zip does not match its sha256, or the key is not pinned
   (`scripts/sign-release.py`). Then it signs the new entries, uploads to R2
   (`publish-r2.sh`, which re-checks every served archive) and pushes a branch
   with the new `registry.json`.
3. Open the registry PR (the link is in the run's summary) and merge it. A PR
   made by the workflow itself would get no CI checks. Run
   `scripts/store-smoke.sh <slug>...`.

## Signing in GitHub

`scripts/setup-ci-signing.sh`, once, on the machine with the key: it asks for
the passphrase and puts the seed and the R2 credentials into the environment
`release`. `--remove` takes them out; without them the second job only prints how
to sign by hand.

- Only runs of `develop` can use the environment, and `develop` takes changes only
  through a PR with green tests. A tag or another branch gets no key.
- The build job runs the code of every dependency, so it has no secrets. The
  signing job builds nothing: actions pinned by commit, tools from Ubuntu.
- What this gives up: whoever can merge to `develop` can publish a signed plugin.
  Keep two-factor sign-in on for everyone who can, and rotate the key (below) if
  an account is lost.
- The desktop app's updater (vynkor-desktop, not released yet) trusts the same
  key for its list of versions, so a leak would reach further than the plugin
  store. Consider a separate key before the first desktop release with updates.
- In use since 2026-12-23. The setup also takes `VYNKOR_SIGN_PASSFILE`.

## By hand

For a build from a tag, a `wipe=true` run, a Mac store, or without the key in
GitHub: in a clean checkout of `origin/develop` with `.env` (R2 credentials):

```sh
scripts/sign-and-publish.sh --run <run id> --dry-run   # optional
scripts/sign-and-publish.sh --run <run id>
```

It does the same with the seed decrypted by gpg (piped, never on disk) and opens
the registry PR itself.

A local build (the `vynkor-release:2204` image, `scripts/release-all.sh`
without a key) goes through the same signer:
`scripts/sign-and-publish.sh --dir <dir with registry.json and dist/>`.

## The key

- The master copy is `~/.sign/vynkor_sign.gpg`: the Ed25519 seed (64 hex), gpg-symmetric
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
- **Try a new signing path with one plugin first.** The first run in GitHub
  stopped before signing, because a runner has no `~/.cache`. A clean
  `ubuntu:24.04` container with a throwaway key (`PINNED_PUBKEYS`) and the real
  build artifact shows such things without touching the store.
- **A pipe hides a failed upload.** Steps that end in `| tee` need
  `set -o pipefail`.
- **`phone` is not in the store.** It takes photos without a window or a sound
  and is made for one phone model; releasing it is the owner's decision. Name the
  plugins in `-f plugins=`: a run without a list would include it.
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

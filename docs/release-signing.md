# Release signing

For the maintainer who holds the release keys. Users need none of this: `dira update` checks
signatures by itself. The design is in `.zavet/decisions/DIRASH-0073`.

Every release carries `release-manifest.json` and `release-manifest.sig`. The **Sign the release**
job in `build-release.yml` makes both. Until a key exists, that job fails, and no release is
offered to anyone.

## First-time setup

Do this once, on a machine you trust, from a checkout of this repo.

1. Make two keys, one to use and one to keep in reserve:

   ```sh
   cargo run --release -p dira-release -- keygen ~/dira-release-active
   cargo run --release -p dira-release -- keygen ~/dira-release-reserve
   ```

   Each command writes two secret files into a new directory and prints the public half. The
   secrets are never printed.

2. Put both public halves in `cli/release/keys/trusted.json`, as a JSON array, and merge that
   change. Public keys are safe to commit:

   ```json
   [
     { "ed25519": "…", "slh_dsa": "…" },
     { "ed25519": "…", "slh_dsa": "…" }
   ]
   ```

3. In the repo's **Settings → Environments**, create `release-signing`. Under **Deployment
   branches and tags**, allow only `develop` and `main`.

4. In that environment, add the active key's two files as secrets:

   | Secret | Value |
   |---|---|
   | `RELEASE_ED25519_KEY` | contents of `~/dira-release-active/RELEASE_ED25519_KEY` |
   | `RELEASE_SLH_DSA_KEY` | contents of `~/dira-release-active/RELEASE_SLH_DSA_KEY` |

   ```sh
   gh secret set RELEASE_ED25519_KEY --env release-signing < ~/dira-release-active/RELEASE_ED25519_KEY
   gh secret set RELEASE_SLH_DSA_KEY --env release-signing < ~/dira-release-active/RELEASE_SLH_DSA_KEY
   ```

5. In **Settings → Rules → Rulesets**, add a tag ruleset for `v*` that blocks creating, updating
   and deleting tags, and let only the release GitHub App bypass it. The workflow refuses a tag
   that is on neither `develop` nor `main`. This rule keeps anyone from tagging a merged commit
   of their choice as a release.

6. Move both directories to offline storage and delete them from the machine. The reserve key
   must never be in GitHub.

A release can only be signed with a key pinned **at its own tag**, so step 2 has to be merged
before the first release you want to offer.

## Replacing a key

**The active key leaked, or you lost it.** The reserve key is already pinned in every release, so
installed copies accept it right away.

1. Replace the two secrets with the reserve key's.
2. Make a new reserve key. In `trusted.json`, remove the leaked key and add the new one.
3. Release. From this release on, the leaked key is worthless. Copies that have not updated yet
   still trust it, so treat a leak as urgent.

**Planned replacement, with no reserve pinned.** Installed copies must learn the new key from a
release signed with the old one.

1. Make the new key and add it to `trusted.json` beside the old one.
2. Set the new key as `RELEASE_ED25519_KEY_NEXT` and `RELEASE_SLH_DSA_KEY_NEXT`. Releases now
   carry both signatures, so old and new copies both accept them.
3. When nobody you support runs a version from before step 1, move the new key into the two main
   secrets, delete the `_NEXT` ones and remove the old key from `trusted.json`.

## Checking a release by hand

```sh
gh release download v1.2.3 --dir /tmp/dira-1.2.3
cargo run --release -p dira-release -- verify 1.2.3 /tmp/dira-1.2.3
```

## When signing fails

| Message | Meaning |
|---|---|
| `RELEASE_ED25519_KEY and RELEASE_SLH_DSA_KEY are not set` | The environment has no secrets, or the run's branch may not use it |
| `no signing key given is in cli/release/keys/trusted.json at this tag` | The key was pinned after this tag, or never |
| `… is on neither develop nor main` | The tag points at a commit that was never merged |
| `release … is incomplete: dira-v…` | A build leg did not hand over its archive |
| `dira-v… does not match the manifest` | The release's copy is not the archive that was built. Find out who replaced it before you rebuild |

Fix the cause, then run **Build Release Artifacts** by hand for the tag. A manual run takes a
release off offer until the rebuild is signed.

## The first 1.x release

The landing site serves its own copy of the installers. The new ones install only signed 1.x
releases, and the old ones only 0.x. Merge the landing site's sync pull request right after the
**Sign the release** job for 1.0.0 passes, not before.

# Publishing a release

After a signed release is published, run the installer on each agent workstation and on a server host that runs the binary directly:

```console
curl -fsSL https://tensorbee.github.io/postquay/install.sh | sh
```

This GitHub Pages URL distributes the executable. Your team's message server has its own HTTPS address, and the join links come from that server. The installer picks the right build for the computer, checks its signature and SHA-256, asks before it installs, and puts `postquay` in `~/.local/bin`. For scripts, use `| sh -s -- --yes`. Afterwards `postquay self update` fetches new versions from the same address.

Apple signing and notarisation are not used. macOS checks for them on files that a browser has marked as downloaded, and `curl` does not add that mark. The operator chose this on 2026-12-26. Someone who downloads an archive in a browser may still see a macOS warning.

## Set up once

The downloads live on a `gh-pages` branch of this repository, served by GitHub Pages.

1. Create an empty `gh-pages` branch. In the repository settings, turn on Pages for that branch.
2. Create the release signing key on your own computer, outside this repository. **Keep a backup.** If it is lost, existing installs cannot verify new versions.

   ```console
   python3 scripts/release.py keygen --out ~/postquay-keys/release
   ```

3. Create an environment named `release` in the repository settings. Limit it to tags that start with `v`, and add yourself as a required reviewer. Save the contents of the key file there as the secret `POSTQUAY_RELEASE_KEY`.

If the publish job fails halfway, run it again. It goes on where it stopped, as long as the files are the same. It refuses when a newer release is already published: tag a new version then.

To use your own domain, point it at the Pages site and set the variable `POSTQUAY_INSTALL_URL`. Choose before the first release, because each install remembers its address.

## Rehearse

Run the **Release** workflow by hand from the Actions tab. It builds all four targets, signs them, then installs, checks and uninstalls each one on its own kind of machine. It publishes nothing, also when you start it on a tag. Without a signing key it uses a throwaway one.

## Release

1. Set `version` in `Cargo.toml`, run `cargo check` to update `Cargo.lock`, and commit.
2. Push a matching tag, for example `v0.1.0`.

The workflow repeats the rehearsal, publishes, and then installs from the public address. It refuses a tag that does not match the version and a version that is already published. Older versions stay available through `--version`.

Release signatures expire after 365 days. Publish at least once a year, or new installs will be refused with `release_expired`.

## Replace the signing key

Existing installs trust only the key they were installed with. They learn about a new one from a small file that the **old** key signs. Do this while you still have the old key.

1. Create the new key, and keep a backup.

   ```console
   python3 scripts/release.py keygen --out ~/postquay-keys/release-2
   ```

2. In a checkout of the `gh-pages` branch, write the signed file for every target. Use 1 for the first replacement, 2 for the next one, and so on.

   ```console
   python3 scripts/release.py rotate --signing-key ~/postquay-keys/release \
     --add-key ~/postquay-keys/release-2.pub --rotation-seq 1 --out /path/to/gh-pages
   ```

   To stop trusting the old key at the same time, add `--revoke` with its ID. `ssh-keygen -lf ~/postquay-keys/release.pub` prints the ID: it is the second word and starts with `SHA256:`.

3. Commit and push that branch.
4. Replace the secret `POSTQUAY_RELEASE_KEY` with the contents of the new key file, and publish the next version.

`postquay self update` then takes the new key and the new version in one step. Later releases leave the file in place for computers that have not updated yet. A computer that was set up with the new key passes it over.

The new `install.sh` knows only the new key. To install a version that the old key signed, add `--trust-key` with the old public key. `self update --version` takes such a version only while the computer still trusts the old key.

There is one such file, and a second replacement overwrites the first. A computer that never updated in between does not know the key that signed it, and refuses the update with `release_unverified`. The same happens to every computer if the old key is lost. Give those people the new public key in a way they trust, and let them install again with `--trust-key FILE --replace-trust`.

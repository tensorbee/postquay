# Publishing a release

Users install Postquay the way they install rustup:

```console
curl -fsSL https://tensorbee.github.io/postquay/install.sh | sh
```

The installer picks the right build for the computer, checks its signature and SHA-256, asks before it installs, and puts `postquay` in `~/.local/bin`. For scripts, use `| sh -s -- --yes`. Afterwards `postquay self update` fetches new versions from the same address.

Apple signing and notarisation are not used. macOS checks for them on files that a browser has marked as downloaded, and `curl` does not add that mark. The operator chose this on 2026-12-26. Someone who downloads an archive in a browser may still see a macOS warning.

## Set up once

The downloads live on a `gh-pages` branch of this repository, served by GitHub Pages.

1. Create an empty `gh-pages` branch. In the repository settings, turn on Pages for that branch.
2. Create the release signing key on your own computer, outside this repository. **Keep a backup.** If it is lost, existing installs cannot verify new versions.

   ```console
   python3 scripts/release.py keygen --out ~/postquay-keys/release
   ```

3. Create an environment named `release` in the repository settings. Limit it to tags that start with `v`, and add yourself as a required reviewer. Save the contents of the key file there as the secret `POSTQUAY_RELEASE_KEY`.

If the publish job fails halfway, run it again. It goes on where it stopped, as long as the files are the same.

To use your own domain, point it at the Pages site and set the variable `POSTQUAY_INSTALL_URL`. Choose before the first release, because each install remembers its address.

## Rehearse

Run the **Release** workflow by hand from the Actions tab. It builds all four targets, signs them, then installs, checks and uninstalls each one on its own kind of machine. It publishes nothing. Without a signing key it uses a throwaway one.

## Release

1. Set `version` in `Cargo.toml`, run `cargo check` to update `Cargo.lock`, and commit.
2. Push a matching tag, for example `v0.1.0`.

The workflow repeats the rehearsal, publishes, and then installs from the public address. It refuses a tag that does not match the version and a version that is already published. Older versions stay available through `--version`.

Release signatures expire after 365 days. Publish at least once a year, or new installs will be refused with `release_expired`.

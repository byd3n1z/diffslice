# Installation and updates

DiffSlice needs Git. Compiler checks also require the toolchain for the target project. Confirm your installed version with `diffslice --version`. Run `diffslice doctor` inside a project to inspect the environment.

## Local source checkout

Use Rust 1.96 or later. Run `cargo install --locked --path .` at the root. Add `--no-default-features` for the smaller CLI without the terminal editor. This also works before release binaries are published.

## Prebuilt binaries

Download an archive and SHA256SUMS.txt from the **same** [GitHub release](https://github.com/byd3n1z/diffslice/releases). Compare the exact archive name and digest before extracting.

| Platform | Archive suffix | Digest command |
| --- | --- | --- |
| Windows x64 | x86_64-pc-windows-msvc.zip | `Get-FileHash -Algorithm SHA256 .\filename.zip` |
| Linux x64 | x86_64-unknown-linux-gnu.tar.gz | `sha256sum filename.tar.gz` |
| Apple Silicon | aarch64-apple-darwin.tar.gz | `shasum -a 256 filename.tar.gz` |
| Intel Mac | x86_64-apple-darwin.tar.gz | `shasum -a 256 filename.tar.gz` |

Replace the filename with the chosen download. Put the extracted binary in a directory on PATH. To check which copy is running, use `Get-Command diffslice` in PowerShell or `command -v diffslice` on Unix.

## Package managers

Starting with the 0.6 release, the Windows ZIP is accompanied by a generated Scoop manifest. Inspect it and use `scoop install .\diffslice.json` once its URL points to the published archive. This is a standalone manifest. It does not add a bucket. On macOS and Linux the attached Homebrew formula includes the release URLs and hashes for supported architectures. The source package also defines cargo-binstall archive paths.

For a local preview build, extract the provided ZIP and run `.\diffslice.exe demo --html invoice.html` in a writable directory. Keep the matching binary available for undo operations. Before downgrading, inspect `diffslice stack history` and back up your work. See [recovery](recovery.md).

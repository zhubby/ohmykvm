# Third-party licenses and notices

ohmykvm is licensed under Apache-2.0. The repository root contains the canonical
Apache License 2.0 text and the project notice. Dependencies retain their own
licenses, copyright statements and notices.

## Generate the inventory

Install the locked web dependencies and make the locked Cargo sources available,
then generate into a new or empty directory.

```sh
npm --prefix web ci
python3 packaging/scripts/third-party-notices.py --output /tmp/ohmykvm-notices
```

Python 3.9 or newer and Cargo are required. Cargo metadata may download uncached
target-specific dependencies. After the complete graph is cached, `--offline`
prevents Cargo network access. The generator itself uses no external Python
packages. It does not build dependencies or publish artifacts.

The generated directory contains `inventory.json`, a short scope description,
and `licenses/cargo` and `licenses/npm` directories. Inventory entries record
package names, versions, declared licenses, upstream source metadata and SHA-256
hashes of the copied legal files. The input lockfile hashes are also recorded.
No timestamps or local source-cache paths are included, so identical locked
inputs and installed package contents produce identical output.

The command exits unsuccessfully for missing license declarations, missing legal
files, missing production web packages, installed versions that disagree with
the lockfile, unreadable legal files or unsafe file paths. Diagnostics are also
recorded in `inventory.json` under `unresolved` when generation reaches that
stage. It never substitutes an SPDX license template for a missing upstream
notice. Existing output contents are left untouched and require a different or
empty output directory for a new run.

The local fixture tests run with `python3 packaging/scripts/test-third-party-notices.py`.

## Scope

- Rust uses the complete `cargo metadata --locked` graph. This conservatively
  includes development, build and target-specific dependencies, some of which
  may be absent from a particular release binary.
- Web dependencies use production entries from `web/package-lock.json`, checked
  against installed `web/node_modules` manifests. Entries marked `dev` are
  excluded. Optional production dependencies, including `devOptional` packages,
  are retained. The web build tools are outside this scope.
- Local workspace crates use the project Apache-2.0 declaration and copies of
  the root `LICENSE` and `NOTICE` files.
- The generator recursively copies license, licence, notice, copying, copyright
  and unlicense filenames, including files inside legal directories and AUTHORS
  files containing license or copyright text. Original
  relative paths and bytes are preserved. Source-control directories, build
  output and nested `node_modules` trees are excluded. Symlinked directories are
  skipped and legal-file symlinks outside their package root are rejected.
- Per-file legal text is bounded at 8 MiB. Binary files are rejected. These
  bounds keep unexpected package contents visible as unresolved diagnostics.
- Bundled AWS-LC and ring legal files are captured recursively, including their
  third-party directories. For bundled SQLite, the generator also extracts its
  complete public-domain notice comment from each `sqlite3.c` amalgamation while
  retaining the crate and SQLCipher license files.

## Verified upstream packaging gaps

The locked `r-efi` packages store their license grants and copyright statements
in `AUTHORS`. These files are included without selecting one of the declared
license alternatives.

The `rsqlite-vfs` 0.1.1 archive declares MIT and omits its repository root
`LICENSE` file. `packaging/licenses/rsqlite-vfs-0.1.1` retains that upstream file
from commit `1bb309784f25c401ddf95131dcde4c4cdad7aee7`, the commit recorded in the
published crate's `.cargo_vcs_info.json`. Its provenance record identifies the
source URL and content hash. The generator verifies the commit, path and hash
before copying this supplemental notice, and does not download replacements
while running.

The current lockfiles produced 167 Rust package records, including four project
crates, and four production web package records. The 321 copied legal and
provenance files had no unresolved diagnostics. Regenerate after dependency
changes since these counts describe this verification only.

## Review and limitations

The declared SPDX expressions are preserved. The generator does not choose an
alternative in a multi-license expression, infer copyright ownership or determine
compatibility with Apache-2.0. A package's top-level declaration may not describe
every embedded file. The copied notices and bundled-source extracts provide
material for review without resolving those questions automatically.

Review the inventory and every unresolved item for the exact release contents.
Keep the generated inventory and legal files with distributed artifacts. A
successful generation confirms the checks above and does not establish a legal
compliance conclusion. This inventory does not cover the operating system,
toolchain or external system packages.

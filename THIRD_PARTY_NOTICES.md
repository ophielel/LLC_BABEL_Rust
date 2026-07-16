# Third-party notices

## CloudflareSpeedTest (`CFST/cfst.exe`)

LLC BABEL invokes the existing, unmodified CloudflareSpeedTest executable as a
separate process. It is not linked into the Rust application.

- Project: <https://github.com/XIU2/CloudflareSpeedTest>
- License: GNU General Public License v3.0
- Bundled SHA-256: `F8B38BBC265E8906D0F8549C84CC70653D8D798319DB63790FC57D018216702A`

Anyone redistributing a package containing this executable must also satisfy
the GPLv3 source and license conveyance requirements. This local packaging
script copies this notice; it does not itself grant redistribution rights.

## Rust dependencies

Rust dependency versions are fixed in `Cargo.lock`. Their license declarations
remain in the corresponding crates. A distributor should regenerate and review
a complete dependency license report for the exact release target.

# Security Policy

## Reporting a Vulnerability

Please report security issues privately through GitHub **Private Vulnerability Reporting**
(Security tab -> *Report a vulnerability*) instead of opening a public issue.

## Security Model & Invariants

- **Memory safety:** `unsafe_code = "forbid"` is enforced workspace-wide.
- **No shell interpolation:** `/system/bin/cmd` and fallback Termux binaries are invoked directly via
  `argv` (never through `sh -c`).
- **CSPRNG abstract sockets:** Each `Termux:API` invocation binds fresh 64-bit random abstract Unix
  socket names with strict read/write deadlines and bounded output ceilings (default 4 MiB).
- **Safe fallback:** Native fast-path errors fall back cleanly to stock `/data/data/com.termux/files/usr/bin/termux-*` binaries.

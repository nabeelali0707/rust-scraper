# Security policy

## Reporting a vulnerability

Do not open a public issue for a security problem. Use GitHub's private
vulnerability reporting on the repository's Security tab, or contact the
maintainer listed in the repository profile. Include the version, the platform,
a minimal reproduction and the impact you expect.

You will get an acknowledgement, and credit in the changelog once a fix ships.

## Supported versions

The latest commit on the default branch gets fixes. This project is pre-1.0, so
fixes may change defaults.

## What counts as a security problem

The crawler takes untrusted input from URLs, `robots.txt` and HTML. In scope:

- A URL, redirect or DNS answer that gets past the network policy (SSRF), for
  example a private, loopback or cloud metadata address that is fetched.
- A way to overwrite or corrupt files outside the configured outputs, or a
  checkpoint that can be tricked into pointing past durable data.
- CSV formula injection (CWE-1236) that is not escaped when
  `csv_escape_formulas` is on.
- A proxy credential that leaks into logs or error messages.
- A remote crash, hang or unbounded memory use caused by a malicious page,
  header or `robots.txt`, when the configured limits should have stopped it.

## Known, intended behaviour

- `--ignore-robots`, `--allow-private-networks` and `--allow-ip` weaken safety on
  purpose. That is the operator's choice.
- `--csv-escape-formulas=false` turns off formula escaping on purpose.
- A page can contain any text, including text that looks like a command or a
  formula. Treat extracted data as untrusted input in the next tool.

# Security

Report a vulnerability privately through GitHub's
[private vulnerability reporting](https://github.com/shutdown57/kivy-time/security/advisories/new),
not in a public issue. Expect an answer within a week.

Supported: the latest release. Before 1.0, fixes go into the next release
only.

In scope: the server's network surfaces (HTTP, RESP, the Unix socket),
token handling, webhook signing, and on-disk data handling (a crafted data
directory or backup must not run code or corrupt other data).

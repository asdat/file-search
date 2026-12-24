# Security policy

## Supported versions

file-search is at an early stage. Only the latest commit on `main` gets security fixes;
there are no maintained release branches yet.

## Reporting a vulnerability

Please report privately through GitHub's private vulnerability reporting:
https://github.com/asdat/file-search/security/advisories/new

Do not open a public issue for a security problem. Useful things to include: the platform,
the command you ran, a file tree or index file that triggers the problem (a script that
creates it is best), and what happened.

## What to expect

- An acknowledgement within a few days.
- An assessment and, for a confirmed issue, a fix on `main` with a regression test. Simple
  fixes usually land within two weeks.
- Credit in the advisory and the fix commit, unless you prefer not to be named.

See [.oss-scanner/threat_model.md](.oss-scanner/threat_model.md) for what is in and out of
scope.

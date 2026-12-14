# airport_express.pem

The RSA private key of the original AirPort Express (AirPlay 1 / RAOP). Senders
(iOS, macOS, iTunes) verify the `Apple-Response` signature against the matching
public key, so every AirPlay 1 receiver has to sign with it. The key was
extracted from AirPort Express firmware in 2011 (James Laird) and has been
public since; every open-source AirPlay 1 receiver ships it.

Copied byte-for-byte (2026-12-13) from shairport-sync `common.c`
(https://github.com/mikebrady/shairport-sync), which carries an MIT-style
licence notice (Copyright (c) James Laird 2013, Mike Brady 2014-2026).
The key itself is Apple's material, not shairport's code.

Licence note for release (HANDOFF section 3.2): keep this file's provenance
note and credit shairport-sync / James Laird in the mod's credits. No other
shairport code is used in this project.

It is not a secret in any sense: it protects nothing on the user's machine.

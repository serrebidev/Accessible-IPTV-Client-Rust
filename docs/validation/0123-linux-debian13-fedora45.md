# 0123 — Linux package for Debian 13 and Fedora 45

The v0.4.48 Linux package did not start on Debian 13 (found
installing it on the owner's Debian 13 server, 2026-12-03):

- built on `ubuntu-latest` (Ubuntu 26.04), it needed
  GLIBC_2.43; Debian 13 has 2.41;
- it linked `libjpeg.so.8` and `libtiff.so.6` through
  wxdragon's `wx-jpeg`/`wx-tiff` features. Debian and Fedora
  ship `libjpeg.so.62`. The app decodes no JPEG or TIFF through
  wx;
- it linked `libgstplayer-1.0`, which most Fedora installs lack;
- 12 of 345 bundled libVLC plugins, the ffmpeg ones among
  them, needed Ubuntu 26.04's `libavcodec.so.62`; Debian 13 has
  `.61`, so the built-in player could not decode most streams.

## The fix

- Release Linux leg runs in a `debian:13` container.
- `wx-jpeg` and `wx-tiff` are off. `build.rs` (app and core)
  links gstplayer only when pkg-config finds it; the release
  container does not install it, so wx builds its plain
  GStreamer backend, as BlindFB has shipped since v0.7.8.
- `tools/linux/bundle-deps.sh` copies everything libVLC and
  its plugins need into `lib/`, except the host's C runtime,
  graphics, display, audio, GTK, GStreamer and GnuTLS, and
  sets `$ORIGIN` RUNPATHs. OpenSSL and nettle are bundled:
  Fedora 45 has OpenSSL 4 and nettle 4 under new sonames.
- New `linux-smoke` job (Debian 13, Fedora 45 containers):
  every ELF file resolves (`tools/linux/check-elves.sh`) and
  the app keeps running under Xvfb. Publish needs it.

## Evidence before the change

A package assembled the same way from Debian 13's libVLC,
plugins and ffmpeg (351 ELF files, 178 bundled libraries):
`check-elves.sh` reports 0 missing in `debian:13` and in
`fedora:45` (glibc 2.44) with a desktop runtime installed; the
bundled ffmpeg encodes MP3 and H.264, decodes both and opens
an HTTPS URL inside `fedora:45`.

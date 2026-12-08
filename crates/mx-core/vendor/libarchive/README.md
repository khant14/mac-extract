# Vendored libarchive 3.8.11

Source: https://github.com/libarchive/libarchive/releases/tag/v3.8.11
(`libarchive-3.8.11.tar.xz`, sha256 `a3dc0872b1b39da34dc18ef1b944f0f11ffd37425d70ae04be679279f1cf43d2`).
License: BSD, see `COPYING`.

`libarchive/` holds the library sources listed in upstream `Makefile.am` (POSIX build)
plus `archive_blake2s_ref.c` / `archive_blake2sp_ref.c`, which configure adds when
libb2 is not used. Tests, Windows files and the command line tools are left out.

`config.h` was generated with:

```sh
MACOSX_DEPLOYMENT_TARGET=11.0 CFLAGS="-mmacosx-version-min=11.0 -isysroot $(xcrun --show-sdk-path)" \
CPPFLAGS=-I/opt/homebrew/include LDFLAGS=-L/opt/homebrew/lib \
./configure --disable-shared --enable-static --disable-bsdtar --disable-bsdcat \
  --disable-bsdcpio --disable-bsdunzip --without-openssl --without-xml2 --with-expat \
  --without-nettle --without-mbedtls --without-libb2 --without-lzo2 --disable-acl \
  --disable-xattr --disable-posix-regex-lib
```

Homebrew headers were used only so configure would detect liblzma, zstd and lz4; the
build links static copies from the `liblzma-sys`, `zstd-sys` and `lz4-sys` crates.
Crypto comes from CommonCrypto (`ARCHIVE_CRYPTO_*_LIBSYSTEM`).

To update: replace `libarchive/`, `COPYING` and regenerate `config.h` the same way.

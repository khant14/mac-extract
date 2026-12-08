# Publishing Zipwell on the Mac App Store

The code side is ready: the App Store build is sandboxed, uses only public APIs
(libarchive is compiled in, see `crates/mx-core/vendor/libarchive`), asks for folder
access when it needs it, and has a full menu bar. What's left needs your Apple account.

## 1. Certificates (once)

Xcode → Settings → Accounts → your team → **Manage Certificates…** → **+**:

- **Apple Distribution** (signs the app)
- **Mac Installer Distribution** (signs the .pkg)

Check they're installed:

```sh
security find-identity -v            # look for "Apple Distribution" and "3rd Party Mac Developer Installer"
```

## 2. App ID and provisioning profile (once)

On developer.apple.com → Certificates, Identifiers & Profiles:

1. **Identifiers → +** → App IDs → App → Platform macOS,
   Bundle ID (explicit) `net.khant.Zipwell`. No extra capabilities are needed.
2. **Profiles → +** → Distribution → **Mac App Store Connect** → pick that App ID and your
   Apple Distribution certificate → download `Zipwell_MAS.provisionprofile`.

## 3. App Store Connect record (once)

appstoreconnect.apple.com → Apps → **+ New App** → macOS, name, primary language,
bundle ID `net.khant.Zipwell`, SKU (anything, e.g. `zipwell`).

## 4. Build and upload

Create `packaging/mas.env` (git-ignored):

```sh
TEAM_ID=XXXXXXXXXX
MAS_APP_SIGN="Apple Distribution: Your Name (XXXXXXXXXX)"
MAS_PKG_SIGN="3rd Party Mac Developer Installer: Your Name (XXXXXXXXXX)"
MAS_PROFILE=packaging/Zipwell_MAS.provisionprofile
```

Then:

```sh
BUILD_NUMBER=1 MAS=1 scripts/bundle.sh     # → dist/Zipwell-0.1.0.pkg
```

Upload `dist/Zipwell-<version>.pkg` with the **Transporter** app (free on the Mac App
Store). Increase `BUILD_NUMBER` for every upload; change `version` in `Cargo.toml` for
each release.

Test the sandbox locally before uploading: `SANDBOX=1 scripts/bundle.sh`, then open an
archive, use Extract Here, and open a multi-part RAR. Each should ask for folder access
once and remember it.

## 5. Listing

- **Category:** Utilities.
- **Subtitle (30 chars):** Fast archive extractor
- **Promotional text:** Open 7z, RAR, ZIP, ISO and more. Compress to 7z, ZIP or tar.zst, multithreaded for Apple silicon.
- **Description:**

  Zipwell opens and creates archives fast, using every core of your Mac.

  • Browse archives like folders, and open or extract just the files you need
  • Extract 7z, RAR (including multi-part and encrypted), ZIP, tar, gz, xz, zst, bz2, ISO, CAB, XAR/pkg, cpio, deb, rpm and LZH
  • Create 7z, ZIP, tar.gz, tar.xz, tar.zst and tar.bz2 archives
  • AES-256 password protection, with optional encrypted file names in 7z
  • Keeps Mac metadata: extended attributes, resource forks and tags
  • Leaves out .DS_Store and __MACOSX clutter
  • Test archives for damage, and benchmark your Mac's compression speed

- **Keywords (100 chars):** `7zip,rar,unrar,zip,unzip,extract,archive,compress,tar,iso,7z,decompress,unarchiver`
- **Screenshots:** `packaging/screenshots/` (four at 2880×1800).
- **Support URL:** https://khant14.github.io/mac-extract/
- **Privacy policy URL:** https://khant14.github.io/mac-extract/privacy.html
- **App Privacy:** "Data Not Collected".
- **Age rating:** no objectionable content → 4+.

## 6. Encryption (export compliance)

Zipwell has its own AES-256 code for encrypted 7z and ZIP archives, so in App Store
Connect answer that the app **uses encryption** and that it is **not** exempt only
because of Apple's OS encryption. It qualifies under the mass-market rule (category
5D992.c), which means you need to file a yearly **self-classification report** with the
U.S. Bureau of Industry and Security. App Store Connect walks you through this. After it's
approved you can add `ITSAppUsesNonExemptEncryption` to the Info.plist to skip the
question on each upload.

## 7. Review notes (paste into "Notes for review")

> Zipwell is an archive utility. To test: open any .zip or .7z with File → Open Archive,
> then use Extract Here. The first time it saves into a folder, the app asks for access
> to that folder (App Sandbox), then remembers the grant. A sample archive is attached.

## Known review risks

- **Name:** guideline 5.2.5 discourages Apple trademarks such as "Mac" in app names.
  Keep a fallback name ready in case review objects.
- **The `mx` command line tool** isn't part of the App Store build (sandboxed tools can't
  run from Terminal). Distribute it separately, e.g. Homebrew or a GitHub release.

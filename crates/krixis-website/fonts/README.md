# Fonts

The one family of the site, served by the site itself at `/fonts/{file}`. It is embedded in the binary with
`include_bytes!` (`src/assets.rs`) and declared in `static/style.css`.

| File                        | Family  | Axes                          | Characters | Size (bytes) |
| --------------------------- | ------- | ----------------------------- | ---------- | ------------ |
| `archivo-2.001-latin.woff2` | Archivo | width 100–125, weight 400–800 | latin      | 57,176       |

The site is in English: the Latin set alone covers its text.

## Source

The [Google Fonts repository](https://github.com/google/fonts) at commit `56384eb502e39b51e8f286b4655f1414241b9e93`
(2026-12-02), file `ofl/archivo/Archivo[wdth,wght].ttf`, version 2.001, SHA-256
`0e094a7d3c7c4c25cf1310c4b30014f1dae9332220b1c2c88f4fa996f0b05053`.

The `METADATA.pb` file next to the TTF names the designers' repository: <https://github.com/googlefonts/Archivo> at
`b5d63988ce19d044d3e10362de730af00526b672`, by Omnibus-Type.

## License

Archivo is under the SIL Open Font License, version 1.1. `OFL-Archivo.txt` is the `OFL.txt` file of the folder above,
unchanged. It declares no Reserved Font Name.

## How the File Was Built

The page uses two widths, 100 for text and 125 for display, and the weights 400 to 800. The width and weight axes are
limited to those ranges rather than fixed to one value: a single file serves every style of the page. The full axes go
from 62 to 125 in width and from 100 to 900 in weight.

Built with fonttools 4.69.1 and brotli 1.2.1 (`uv run --with 'fonttools[woff]' …`):

```sh
LATIN="U+0000-00FF,U+0131,U+0152-0153,U+02BB-02BC,U+02C6,U+02DA,U+02DC,U+0304,U+0308,U+0329,U+2000-206F,U+20AC,U+2122,U+2191,U+2193,U+2212,U+2215,U+FEFF,U+FFFD"
FEATURES="calt,ccmp,dnom,frac,kern,liga,locl,mark,mkmk,numr,pnum,tnum"

fonttools varLib.instancer "Archivo[wdth,wght].ttf" wdth=100:125 wght=400:800 -o archivo.ttf
pyftsubset archivo.ttf --unicodes="$LATIN" --layout-features="$FEATURES" --flavor=woff2 \
  --output-file=archivo-2.001-latin.woff2
```

The character range and the feature list are the ones of the Google Fonts stylesheet for the Latin set.

## Updating the Font

The version is part of the file name because `/fonts/{file}` is served with `Cache-Control: immutable`. A new version
needs a new file name, in `src/assets.rs`, `static/style.css` and `templates/base.html`. The tests of
`src/router_tests.rs` check that the three agree.

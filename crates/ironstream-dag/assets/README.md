# Bundled font

`Roboto-Regular.ttf` — Roboto Regular by Google, Apache License 2.0
(https://github.com/googlefonts/roboto). The same file the CADbuildr OCCT
kernel bundles as its default text font, so Text / TextOnPath glyphs match it.

`Poppins-Regular-latin.ttf` — Poppins Regular (latin subset) by the Poppins
Project Authors / Indian Type Foundry, SIL Open Font License 1.1 (full text
in `Poppins-OFL.txt`, https://github.com/itfoundry/Poppins). It is
`@fontsource/poppins@5.3.0` `files/poppins-latin-400-normal.woff`, the file
replicad's SVGShape fetches for `font-family="poppins"`, unpacked from WOFF to
TTF (tables unchanged). SVGShape `<text>` uses it so glyphs match OCCT.

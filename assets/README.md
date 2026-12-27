`NotoSansCJKtc-Regular-subset.otf`：Noto Sans CJK TC Regular，© 2014-2021 Adobe，授權為 SIL Open Font License 1.1（`OFL.txt`）。
來源是 https://github.com/notofonts/noto-cjk 的 `Sans/OTF/TraditionalChinese/NotoSansCJKtc-Regular.otf`，所有字元都保留，只去掉直排、微調資訊和日文以外的地區字形：

```
pyftsubset NotoSansCJKtc-Regular.otf --unicodes='*' --layout-features=kern,locl,ccmp,mark \
  --layout-scripts=DFLT.*,latn.dflt,latn.JAN,hani.dflt,hani.JAN,kana.dflt,kana.JAN,cyrl.dflt,grek.dflt \
  --no-hinting --drop-tables+=vhea,vmtx,VORG,BASE --output-file=NotoSansCJKtc-Regular-subset.otf
```

`icon-screen.png`：`web/icon.svg` 轉成 400 × 310 的圖片，背景透明。

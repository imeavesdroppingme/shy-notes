# Icon sources

`icon-original-opaque.png` is the original 512px master. Its dark surround is opaque,
so every derived icon is cut from it with `scripts/make-icons.swift`.

Regenerate everything from the repo root:

```sh
M=assets/icon-src/icon-original-opaque.png
swift scripts/make-icons.swift $M assets/icon-src/app-icon-1024.png 1024 app
pnpm tauri icon assets/icon-src/app-icon-1024.png        # all bundle icons in src-tauri/icons
swift scripts/make-icons.swift $M src-tauri/icons/tray.png 64 crop
swift scripts/make-icons.swift $M src-tauri/icons/tray-template.png 64 template
swift scripts/make-icons.swift $M src/assets/app-icon.png 64 crop   # title bar
```

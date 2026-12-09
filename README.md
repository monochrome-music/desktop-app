# Monochrome Desktop

Desktop app for [Monochrome](https://github.com/monochrome-music/monochrome), built with Tauri.

## Download

Grab the latest build from the [Releases](https://github.com/monochrome-music/desktop-app/releases/latest) page:

- **macOS (Apple Silicon):** `Monochrome.Desktop_<version>_aarch64.dmg`
- **Windows:** `.msi` or `.exe` installer
- **Linux:** `.AppImage`, `.deb` or `.rpm`

## macOS: "app is damaged and can't be opened"

The macOS build isn't notarized by Apple, so Gatekeeper may block it with a "damaged" or "can't be opened" message. To fix:

1. Open the `.dmg` and drag **Monochrome Desktop** into **Applications**.
2. Open **Terminal** and run:

    ```sh
    xattr -cr "/Applications/Monochrome Desktop.app"
    ```

3. Launch the app normally.

You only need to do this once per install. If you put the app somewhere other than Applications, change the path to match.

## Development

```sh
bun install
bun run tauri dev
```

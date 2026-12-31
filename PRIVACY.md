# Privacy Policy

*Last updated: December 30, 2026*

**T-explorer** runs entirely offline on your PC.

- **Zero data collection.** T-explorer does not collect, transmit, or share personal information, usage telemetry, analytics, or crash reports.
- **No network access of its own.** T-explorer never contacts any external server. Network paths are only accessed when you explicitly open them.
- **No accounts, no cloud, no AI bloat.**
- **Local storage only**, inside `%LOCALAPPDATA%\T-explorer`:
  - `config.ini`: preferences (theme, scaling, toggles, window placement, pane sizes).
  - `clipboard_history.tsv` and `clipboard_boot.id`: text-only `Win+V` clipboard history (images/screenshots are kept in bounded RAM only and never written to disk; copied files/folders are strictly excluded).
  - `folders\*.thumbs26.db`: cached thumbnails and per-folder view/sort settings. If *Store thumbnails inside folders* is enabled, a hidden `thumbs26.db` is stored inside each folder instead.
  - *(older versions)* `RecycleBin\` and `X:\.TExplorerBin\`: a private bin. Normal `Delete` now uses Windows' own Recycle Bin instead, and anything left there is handed over to it on the next start.
  - `index\*.e26idx`: optional fallback search index (disabled by default; Everything IPC is used when available).
- **Safe Windows integration.** The optional *Set as default file manager* toggle writes strictly under `HKEY_CURRENT_USER` (no admin elevation required, never modifies `Winlogon\Shell` or `explorer.exe` desktop/taskbar) and cleanly removes its keys when toggled off.
- **Questions or bugs:** open an issue at [github.com/toufiqq40/T-explorer/issues](https://github.com/toufiqq40/T-explorer/issues).

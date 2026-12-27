# DriverViewer

A fast disk space analyzer for Windows, in the style of WizTree.

- Reads the NTFS master file table directly when run as administrator; otherwise walks folders in parallel
- Sortable folder tree, largest files with search, file types, and a treemap
- Right-click to open in Explorer, copy the path, zoom the treemap or delete
- Delete moves the selected item to the Recycle Bin, Shift+Delete erases it permanently (both ask first)
- CSV export

## Download

Get `driverviewer.exe` from the [latest release](https://github.com/fille382/driverviewer/releases/latest).
No installation is needed.

## Build and run

    cargo build --release
    target\release\driverviewer.exe

## Command line

    driverviewer --drive C:                 open the window and scan
    driverviewer --scan C: --top 20         print a summary
    driverviewer --scan C: --csv out.csv    save every file and folder

## Good to know

- "On disk" is the space really used; "Size" is the length of the files. They differ for
  compressed, sparse and online-only files.
- Files with several hard links are counted once, on the first link found.
- Very small files stored inside the MFT show 0 B on disk in the fast scan, because their space
  is already part of `$MFT`.
- Junctions and symbolic links are listed but not followed.

## Code

| File | Purpose |
| --- | --- |
| `src/scan/mft.rs` | Fast NTFS scan |
| `src/scan/walk.rs` | Parallel folder walk |
| `src/tree.rs` | File tree, totals, CSV |
| `src/treemap.rs` | Treemap layout and shading |
| `src/app.rs` | Window |
| `src/win.rs` | Windows API wrappers |

`cargo test` runs the tests. `cargo test -- --ignored` also tests the Recycle Bin.

## License

[MIT](LICENSE)

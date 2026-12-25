<p align="center">
  <img src="img/icon.png" alt="Timba" width="128">
</p>

<h1 align="center">Timba</h1>

<p align="center">A small, fast image viewer written in Rust. Plays animated GIFs too.</p>

---

## Features

- Opens PNG, JPEG, GIF (animated), WebP, BMP, TIFF, ICO, TGA, PNM, QOI, HDR and EXR
- Image scales to fit the window and keeps its aspect ratio
- Every image opens in its own window
- Remembers the images dropped onto a window, so you can scroll back to earlier ones
- Left / right arrows step through the images in the folder, in the order Dolphin shows them
- Drag and drop
- Native Wayland, with X11 as a fallback

## Usage

```sh
timba path/to/image.png
```

| Action           | Result                         |
| ---------------- | ------------------------------ |
| Double click     | Toggle maximize                |
| Right click      | Copy the image path            |
| Mouse wheel      | Go back / forward in history   |
| Left / Right     | Previous / next image in folder |
| Drop a file      | Open it                        |

Running `timba` with no argument opens an empty window you can drop images onto.

## Install on NixOS

Add Timba to your system `flake.nix`:

```nix
{
  inputs.timba = {
    url = "github:madprops/timba";
    # Required: build against your system's nixpkgs so the
    # GPU drivers (Mesa) and glibc versions match.
    inputs.nixpkgs.follows = "nixpkgs";
  };

  outputs = { nixpkgs, timba, ... }: {
    nixosConfigurations.<host> = nixpkgs.lib.nixosSystem {
      modules = [
        ({ pkgs, ... }: {
          environment.systemPackages = [
            timba.packages.${pkgs.stdenv.hostPlatform.system}.default
          ];
        })
      ];
    };
  };
}
```

There's also an overlay if you prefer `pkgs.timba`: `nixpkgs.overlays = [ timba.overlays.default ];`

To try it without installing:

```sh
nix run github:madprops/timba -- image.png
```

### KDE Plasma

The package installs a desktop entry, so Timba appears in the app menu and
under **Open With** in Dolphin. To make it the default image viewer, go to
**System Settings → Default Applications → File Associations**.

## Development

```sh
nix develop
cargo run --release -- image.png
```

## Driving a window from a script

Start Timba with `--stdin` and it also opens every image path written to its
standard input, one per line:

```sh
(echo "$PWD/a.png"; sleep 5; echo "$PWD/b.png"; sleep 5) | timba --stdin
```

`timber.py` uses this to show a random picture from a folder every minute.

## License

[GPL-3.0-or-later](LICENSE)

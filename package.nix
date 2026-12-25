{ lib
, rustPlatform
, makeDesktopItem
, copyDesktopItems
, wayland
, libxkbcommon
, libGL
, vulkan-loader
, libx11
, libxcursor
, libxrandr
, libxi
}:

let
  # eframe/winit/wgpu dlopen() these at runtime, so they must be on the rpath.
  runtimeLibs = [
    wayland
    libxkbcommon
    libGL
    vulkan-loader
    # X11 fallback (e.g. when started outside a Wayland session)
    libx11
    libxcursor
    libxrandr
    libxi
  ];

  mimeTypes = [
    "image/png"
    "image/jpeg"
    "image/gif"
    "image/webp"
    "image/bmp"
    "image/tiff"
    "image/x-icon"
    "image/vnd.microsoft.icon"
    "image/x-tga"
    "image/x-portable-anymap"
    "image/x-portable-bitmap"
    "image/x-portable-graymap"
    "image/x-portable-pixmap"
    "image/qoi"
    "image/vnd.radiance"
    "image/x-exr"
  ];
in
rustPlatform.buildRustPackage {
  pname = "timba";
  version = "2.1.0";

  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      ./Cargo.toml
      ./Cargo.lock
      ./src
      ./img
    ];
  };

  cargoLock.lockFile = ./Cargo.lock;

  nativeBuildInputs = [ copyDesktopItems ];

  desktopItems = [
    (makeDesktopItem {
      name = "timba";
      desktopName = "Timba";
      genericName = "Image Viewer";
      comment = "Minimal image viewer with animated GIF support";
      exec = "timba %f";
      icon = "timba";
      startupWMClass = "timba";
      categories = [ "Graphics" "Viewer" ];
      mimeTypes = mimeTypes;
    })
  ];

  postInstall = ''
    install -Dm644 img/icon.png $out/share/icons/hicolor/256x256/apps/timba.png
    install -Dm644 img/icon.svg $out/share/icons/hicolor/scalable/apps/timba.svg
  '';

  postFixup = ''
    patchelf --add-rpath "${lib.makeLibraryPath runtimeLibs}" $out/bin/timba
  '';

  passthru = { inherit runtimeLibs; };

  meta = {
    description = "Minimal image viewer with animated GIF support";
    license = lib.licenses.gpl3Plus;
    mainProgram = "timba";
    platforms = lib.platforms.linux;
  };
}

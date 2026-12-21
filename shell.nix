{ pkgs ? import <nixpkgs> {} }:
pkgs.mkShell {
  packages = with pkgs; [ zenity cargo rustc rustfmt clippy pkg-config libusb1 ];
  # eframe/winit load these at runtime via dlopen.
  LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath (with pkgs; [ libGL libxkbcommon wayland libx11 libxcursor libxi libxrandr dbus ]);
}

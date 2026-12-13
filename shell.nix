{ pkgs ? import <nixpkgs> {} }:

let
  libs = with pkgs; [
    libGL
    libglvnd
    libxkbcommon
    fontconfig
    freetype
    wayland
    xorg.libX11
    xorg.libXcursor
    xorg.libXi
    xorg.libXrandr
  ];
  mingw = pkgs.pkgsCross.mingwW64.stdenv.cc;
  mingwPthreads = pkgs.pkgsCross.mingwW64.windows.pthreads;
in
pkgs.mkShell {
  nativeBuildInputs = with pkgs; [ pkg-config mingw ];
  buildInputs = libs;
  shellHook = ''
    export LD_LIBRARY_PATH="${pkgs.lib.makeLibraryPath libs}:/run/opengl-driver/lib''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
    export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER="${mingw}/bin/${mingw.targetPrefix}cc"
    export CC_x86_64_pc_windows_gnu="${mingw}/bin/${mingw.targetPrefix}cc"
    export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_RUSTFLAGS="-L native=${mingwPthreads}/lib"
  '';
}

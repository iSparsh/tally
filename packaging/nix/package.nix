{
  lib,
  stdenv,
  rustPlatform,
  pkg-config,
  cmake,
  patchelf,
  glib,
  xz,
  zstd,
  fontconfig,
  wayland,
  libxkbcommon,
  vulkan-loader,
  libheif,
  dav1d,
  icu,
  gst_all_1,
}:
let
  root = ../..;
  cargoToml = lib.importTOML (root + "/Cargo.toml");
  runtimeLibs = [
    fontconfig
    wayland
    libxkbcommon
    vulkan-loader
    libheif
    dav1d
    icu
    gst_all_1.gstreamer
    gst_all_1.gst-plugins-base
  ];
in
rustPlatform.buildRustPackage {
  pname = "tally-fm";
  inherit (cargoToml.workspace.package) version;

  src = lib.fileset.toSource {
    inherit root;
    fileset = lib.fileset.unions [
      (root + "/Cargo.toml")
      (root + "/Cargo.lock")
      (root + "/app")
      (root + "/crates")
      (root + "/assets")
      (root + "/Makefile")
      (root + "/LICENSE")
      (root + "/README.md")
    ];
  };

  cargoLock = {
    lockFile = root + "/Cargo.lock";
    allowBuiltinFetchGit = true;
  };

  nativeBuildInputs = [
    pkg-config
    cmake
    patchelf
  ];
  buildInputs = [
    glib
    xz
    zstd
    fontconfig
  ];
  dontUseCmakeConfigure = true;
  cargoBuildFlags = [
    "-p"
    "tally"
  ];
  doCheck = false;

  installPhase = ''
    runHook preInstall
    make stage PREFIX=$out SYSTEMD_USER_DIR=$out/lib/systemd/user \
      BIN=target/${stdenv.hostPlatform.rust.cargoShortTarget}/release/tally
    runHook postInstall
  '';

  postFixup = ''
    patchelf --add-rpath ${lib.makeLibraryPath runtimeLibs} $out/bin/tally
  '';

  meta = {
    description = cargoToml.workspace.package.description;
    homepage = cargoToml.workspace.package.repository;
    license = lib.licenses.mit;
    platforms = lib.platforms.linux;
    mainProgram = "tally";
  };
}

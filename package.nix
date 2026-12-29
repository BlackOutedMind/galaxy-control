{
  lib,
  rustPlatform,
  pkg-config,
  makeWrapper,
  dbus,
  iw,
  xdg-utils,
}:

rustPlatform.buildRustPackage {
  pname = "galaxy-control";
  version = (lib.importTOML ./Cargo.toml).package.version;

  src = lib.fileset.toSource {
    root = ./.;
    fileset = lib.fileset.unions [
      ./Cargo.toml
      ./Cargo.lock
      ./src
      ./tests
      ./examples
      ./data
    ];
  };
  cargoLock.lockFile = ./Cargo.lock;

  nativeBuildInputs = [
    pkg-config
    makeWrapper
  ];
  buildInputs = [ dbus ];
  # The tests start a private dbus-daemon.
  nativeCheckInputs = [ dbus ];

  postInstall = ''
    wrapProgram $out/bin/galaxy-control --suffix PATH : ${
      lib.makeBinPath [
        iw
        xdg-utils
      ]
    }
    install -Dm644 data/io.github.BlackOutedMind.GalaxyControl.service -t $out/share/dbus-1/services
    substituteInPlace $out/share/dbus-1/services/*.service --replace-fail @bin@ $out/bin
  '';

  meta = {
    homepage = "https://github.com/BlackOutedMind/galaxy-control";
    description = "Use this PC's keyboard and mouse on a Galaxy phone or tablet through Samsung Multi Control";
    license = lib.licenses.gpl3Plus;
    platforms = lib.platforms.linux;
    mainProgram = "galaxy-control";
  };
}

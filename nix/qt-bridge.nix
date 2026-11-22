{
  stdenv,
  cmake,
  qt6,
}:
stdenv.mkDerivation {
  pname = "yacht-qt-plugin";
  version = "0.1.0";
  src = ../contrib/qt-bridge;
  nativeBuildInputs = [
    cmake
    qt6.wrapQtAppsHook
  ];
  buildInputs = [ qt6.qtbase ];
  # This is a plugin, not an app, so there is nothing to wrap
  dontWrapQtApps = true;
}

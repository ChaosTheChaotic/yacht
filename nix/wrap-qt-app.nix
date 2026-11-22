# Use as yacht.lib.wrapQtApp pkgs { package; bin ? meta.mainProgram; }
# Loads the Qt bridge into one program only, replacing just bin/<bin>
#
# The plugin must be built against the same Qt as the app, or Qt refuses to load it
# Make the apps flake follow your nixpkgs
pkgs:
{
  package,
  bin ? (package.meta.mainProgram or package.pname or package.name),
}:
let
  plugin = pkgs.callPackage ./qt-bridge.nix { };
in
pkgs.symlinkJoin {
  name = "${package.pname or package.name}-yacht";
  paths = [ package ];
  nativeBuildInputs = [ pkgs.makeWrapper ];
  postBuild = ''
    rm $out/bin/${bin}
    makeWrapper ${package}/bin/${bin} $out/bin/${bin} \
      --suffix QT_QPA_GENERIC_PLUGINS , yacht \
      --prefix QT_PLUGIN_PATH : ${plugin}/lib/qt-6/plugins
  '';
  meta = (package.meta or { }) // {
    mainProgram = bin;
  };
}

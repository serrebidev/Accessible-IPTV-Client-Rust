# Accessible IPTV Client as a Nix package, for Sona Linux (sonalinux.com) and other NixOS systems.
# Try it with: nix-build -E 'with import <nixpkgs> { }; callPackage ./package.nix { }'
# When ship-shape's rev in Cargo.lock moves, its outputHashes line moves with it.
{ lib, rustPlatform, cmake, ninja, pkg-config, gettext, makeWrapper
, wrapGAppsHook3, copyDesktopItems, makeDesktopItem, wxwidgets_3_3, gtk3, webkitgtk_4_1
, libsecret, libnotify, SDL2, libpng, libjpeg, libtiff, expat, libxkbcommon, libxtst, libGL, libGLU
, openssl, gst_all_1, libvlc, mpv-unwrapped, ffmpeg, xdg-utils }:

rustPlatform.buildRustPackage {
  pname = "accessible-iptv-client";
  version = (lib.importTOML ./crates/iptv-app/Cargo.toml).package.version;
  src = lib.cleanSource ./.;

  cargoLock = {
    lockFile = ./Cargo.lock;
    outputHashes."ship-shape-0.6.0" = "sha256-sjPmjwSjkaC8BcK7QZQ9SxCkhZ255JApnCknsUXfsvI=";
  };
  cargoBuildFlags = [ "-p" "iptv-app" ];
  # The release workflow runs the tests; some of them need the network.
  doCheck = false;

  nativeBuildInputs = [ cmake ninja pkg-config gettext rustPlatform.bindgenHook makeWrapper wrapGAppsHook3 copyDesktopItems ];
  # No gst-plugins-bad: with it wxWidgets wants libgstplayer.
  buildInputs = [ gtk3 webkitgtk_4_1 libsecret libnotify SDL2 libpng libjpeg libtiff expat libxkbcommon libxtst libGL libGLU openssl ]
    ++ (with gst_all_1; [ gstreamer gst-plugins-base gst-plugins-good gst-libav ]);
  dontUseCmakeConfigure = true;
  dontUseNinjaBuild = true;
  dontUseNinjaInstall = true;
  dontWrapGApps = true;

  # wxdragon-sys downloads wxWidgets unless it is given the source.
  preBuild = ''
    cp -r ${wxwidgets_3_3.src} "$NIX_BUILD_TOP/wxWidgets"
    chmod -R u+w "$NIX_BUILD_TOP/wxWidgets"
    export WXWIDGETS_DIR="$NIX_BUILD_TOP/wxWidgets"
    # nixpkgs asks for system libraries here; build the bundled ones, as releases do.
    unset LIBSQLITE3_SYS_USE_PKG_CONFIG
  '';

  # The app looks for its guides beside its executable.
  postInstall = ''
    mkdir -p $out/lib/accessible-iptv-client/docs
    mv $out/bin/iptv-app $out/lib/accessible-iptv-client/iptv-app
    cp -r docs/help $out/lib/accessible-iptv-client/docs/
  '';

  desktopItems = [
    (makeDesktopItem {
      name = "accessible-iptv-client";
      desktopName = "Accessible IPTV Client";
      comment = "Live TV and video player for screen reader users";
      exec = "accessible-iptv-client";
      categories = [ "AudioVideo" "Video" "TV" ];
    })
  ];

  # libVLC and libmpv are opened at run time, so nothing else puts them on the library path.
  postFixup = ''
    patchelf --add-rpath ${lib.makeLibraryPath [ libvlc mpv-unwrapped ]} $out/lib/accessible-iptv-client/iptv-app
    makeWrapper $out/lib/accessible-iptv-client/iptv-app $out/bin/accessible-iptv-client \
      "''${gappsWrapperArgs[@]}" \
      --suffix PATH : ${lib.makeBinPath [ ffmpeg xdg-utils ]}
  '';

  meta = {
    description = "Accessible Live TV and video player for screen reader users";
    homepage = "https://github.com/serrebidev/Accessible-IPTV-Client-Rust";
    license = with lib.licenses; [ mit asl20 ];
    mainProgram = "accessible-iptv-client";
    platforms = lib.platforms.linux;
  };
}

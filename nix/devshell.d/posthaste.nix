{
  pkgs,
  system,
  theor-project,
}:

let
  # rustc, cargo, rustfmt, clippy, rust-analyzer and rust-src at the version
  # rust-toolchain.toml pins, the same file rustup reads in CI and releases.
  rustToolchain = theor-project.lib.rustToolchainFromFile pkgs ../../rust-toolchain.toml;
  playwrightBrowsers = pkks: pkks.playwright-driver.browsers;
  linuxBrowserRuntime = with pkgs; [
    glib
    nspr
    nss
    dbus
    atk
    at-spi2-atk
    cups
    expat
    libxkbcommon
    pango
    cairo
    alsa-lib
    udev
    mesa
    libx11
    libxcomposite
    libxdamage
    libxext
    libxfixes
    libxrandr
    libxcb
  ];
in
{
  packages = [
    pkgs.gnupg
    rustToolchain
    pkgs.pkg-config
    pkgs.nodejs_22
    pkgs.bun
    pkgs.playwright-driver
    (playwrightBrowsers pkgs)
    pkgs.stalwart
    pkgs.tmux
    pkgs.overmind
    pkgs.python3
  ]
  ++ pkgs.lib.optionals pkgs.stdenv.hostPlatform.isLinux (
    [
      # Linker used by .cargo/config.toml on Linux (-fuse-ld=mold). mold is far
      # lighter on memory and faster than the default bfd linker, which matters
      # for Posthaste's large test binaries. Declared here so the committed cargo
      # config never depends on a linker that merely happens to be on PATH.
      pkgs.mold
      pkgs.webkitgtk_4_1
      pkgs.libsoup_3
      pkgs.gtk3
      pkgs.glib-networking
      pkgs.openssl
      pkgs.libayatana-appindicator
    ]
    ++ linuxBrowserRuntime
  );

  shellHook = ''
    export POSTHASTE_OAUTH_SECRETS_FILE="$FLAKE_ROOT/secrets/oauth.yaml"
    export GIO_EXTRA_MODULES="${pkgs.lib.optionalString pkgs.stdenv.hostPlatform.isLinux "${pkgs.glib-networking}/lib/gio/modules"}"
    export PLAYWRIGHT_BROWSERS_PATH="${playwrightBrowsers pkgs}"
    export PLAYWRIGHT_SKIP_BROWSER_DOWNLOAD=1
    export PLAYWRIGHT_NODEJS_PATH="${pkgs.nodejs_22}/bin/node"
    export POSTHASTE_PLAYWRIGHT_CLI="${pkgs.playwright-driver}/cli.js"
    export RUST_SRC_PATH="${rustToolchain}/lib/rustlib/src/rust/library"

    posthaste_export_sops_secret() {
      local secret_path="$1"
      local env_name="$2"
      local secret_value

      if [ ! -f "$POSTHASTE_OAUTH_SECRETS_FILE" ] || [ ! -f "$SOPS_AGE_KEY_FILE" ]; then
        return 0
      fi

      secret_value="$(sops --decrypt --extract "$secret_path" "$POSTHASTE_OAUTH_SECRETS_FILE" 2>/dev/null || true)"
      if [ -n "$secret_value" ] && [ "$secret_value" != "null" ]; then
        export "$env_name=$secret_value"
      fi
    }

    posthaste_export_sops_secret '["google_oauth_client_secret"]' VITE_GOOGLE_OAUTH_CLIENT_SECRET
    posthaste_export_sops_secret '["microsoft_oauth_client_secret"]' VITE_MICROSOFT_OAUTH_CLIENT_SECRET
    unset -f posthaste_export_sops_secret
  '';
}

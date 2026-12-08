self:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.programs.yacht;
  pick = pkgs.writeShellApplication {
    name = "yacht-pick";
    runtimeInputs = [
      cfg.package
      pkgs.fzf
      pkgs.chafa
      pkgs.coreutils
    ];
    text = builtins.readFile ../scripts/yacht-pick;
  };
  skipCond = lib.concatMapStrings (v: " && -z \$" + v) cfg.ttyWrapSkipIfSet;
in
{
  options.programs.yacht = {
    enable = lib.mkEnableOption "yacht clipboard history";
    package = lib.mkOption {
      type = lib.types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
    };
    maxEntries = lib.mkOption {
      type = lib.types.ints.positive;
      default = 10000;
    };
    maxSizeMiB = lib.mkOption {
      type = lib.types.ints.positive;
      default = 3072;
      description = "Cap on total compressed size of unpinned entries.";
    };
    waylandWatcher = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = "Capture the Wayland clipboard (Hyprland session).";
    };
    zshIntegration = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = "Bind ctrl+y to the history picker in zsh.";
    };
    ttyWrap = lib.mkOption {
      type = lib.types.bool;
      default = false;
      description = ''
        Re-exec bare-TTY zsh under `yacht wrap`. It taps OSC 52 copies from the
        byte stream and pushes copies made on other TTYs or bcon sessions into
        this terminal, including ones that log in later.
      '';
    };
    ttyWrapSkipIfSet = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [ "SOME_ENV_VAR" ];
      description = "Don't wrap when any of these environment variables is set (shells that other tools start and must not see re-exec'd).";
    };
    handoff = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [ ];
      example = [ "fbbrowser" ];
      description = "Any commands that must be run on a real VT. They become zsh functions which run through yacht handoff";
    };
  };

  config = lib.mkIf cfg.enable {
    home.packages = [
      cfg.package
      pick
    ]
    ++ lib.optional cfg.waylandWatcher pkgs.wl-clipboard;

    # Starts on every login, TTY or graphical, and all capture paths share it
    systemd.user.services.yachtd = {
      Unit.Description = "yacht clipboard history daemon";
      Service = {
        ExecStart = "${cfg.package}/bin/yacht daemon --max-entries ${toString cfg.maxEntries} --max-mib ${toString cfg.maxSizeMiB}";
        RuntimeDirectory = "yacht";
        RuntimeDirectoryMode = "0700";
        Restart = "on-failure";
        RestartSec = 2;
        NoNewPrivileges = true;
      };
      Install.WantedBy = [ "default.target" ];
    };

    systemd.user.services.yacht-watch = lib.mkIf cfg.waylandWatcher {
      Unit = {
        Description = "yacht Wayland clipboard watcher";
        After = [
          "graphical-session.target"
          "yachtd.service"
        ];
        Requires = [ "yachtd.service" ];
        PartOf = [ "graphical-session.target" ];
      };
      Service = {
        ExecStart = "${cfg.package}/bin/yacht watch";
        Environment = [ "PATH=${lib.makeBinPath [ pkgs.wl-clipboard ]}" ];
        Restart = "on-failure";
        RestartSec = 2;
      };
      Install.WantedBy = [ "graphical-session.target" ];
    };

    programs.zsh.initContent = lib.mkIf cfg.zshIntegration (
      lib.mkMerge [
        # Runs first so the shell isnt set up twice
        # Bare TTYs only, since Wayland terminals pass OSC 52 to the compositor, which the watcher sees
        (lib.mkIf cfg.ttyWrap (
          lib.mkBefore ''
            if [[ -o interactive && -t 0 && -t 1 && -z $YACHT_WRAPPED && -z $WAYLAND_DISPLAY && -z $DISPLAY && $TERM != dumb${skipCond} ]]; then
              exec ${cfg.package}/bin/yacht wrap -- zsh
            fi
          ''
        ))
        (lib.mkAfter ''
          yacht-pick-widget() {
            local sel
            sel=$(yacht-pick 2>/dev/null </dev/tty) || { zle reset-prompt; return 0 }
            LBUFFER+="$sel"
            zle reset-prompt
          }
          zle -N yacht-pick-widget
          yacht-bind-keys() {
            bindkey -M emacs '^Y' yacht-pick-widget
            bindkey -M viins '^Y' yacht-pick-widget
            bindkey -M vicmd '^Y' yacht-pick-widget
          }
          yacht-bind-keys
          # zsh-vi-mode sets up its keymaps late, so bind again after it
          zvm_after_init_commands+=(yacht-bind-keys)
          zvm_after_lazy_keybindings_commands+=(yacht-bind-keys)
        '')
        (lib.mkIf (cfg.handoff != [ ]) (
          lib.mkAfter (
            lib.concatMapStrings (n: ''
              ${n}() { ${cfg.package}/bin/yacht handoff -- ${n} "$@"; }
            '') cfg.handoff
          )
        ))
      ]
    );
  };
}

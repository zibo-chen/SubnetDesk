#include <dlfcn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <string>
#include <unistd.h>
#include "graphics_runtime.h"
#include "my_application.h"

#define RUSTDESK_LIB_PATH "librustdesk.so"
typedef bool (*RustDeskCoreMain)();
bool gIsConnectionManager = false;

void print_help_install_pkg(const char* so);

static RustDeskCoreMain load_core_main(std::string& error) {
  // A present bundle library belongs to this runner. Falling through to the
  // loader's search path after it fails could mix different app versions.
  g_autofree gchar* executable = g_file_read_link("/proc/self/exe", nullptr);
  g_autofree gchar* directory = executable ? g_path_get_dirname(executable) : nullptr;
  g_autofree gchar* bundled = directory
      ? g_build_filename(directory, "lib", RUSTDESK_LIB_PATH, nullptr)
      : nullptr;
  const char* path = bundled &&
      g_file_test(bundled, static_cast<GFileTest>(G_FILE_TEST_EXISTS | G_FILE_TEST_IS_SYMLINK))
      ? bundled : RUSTDESK_LIB_PATH;
  // Resolve the core's symbols here so an incompatible library reaches the
  // startup error dialog before it can abort the process during its first call.
  void* core = dlopen(path, RTLD_NOW);
  if (!core) {
    const char* detail = dlerror();
    error = std::string("Failed to load ") + path;
    if (detail) {
      error += std::string("\n") + detail;
      const std::string loader_error(detail);
      const auto missing = loader_error.find(
          ": cannot open shared object file: No such file or directory");
      if (missing != std::string::npos) {
        const auto dependency = loader_error.substr(0, missing);
        if (dependency != path) print_help_install_pkg(dependency.c_str());
      }
    }
    return nullptr;
  }

  dlerror();
  auto core_main = reinterpret_cast<RustDeskCoreMain>(dlsym(core, "rustdesk_core_main"));
  const char* detail = dlerror();
  if (!core_main || detail) {
    error = std::string("Cannot find rustdesk_core_main in ") + path;
    if (detail) error += std::string("\n") + detail;
    return nullptr;
  }
  return core_main;
}

static bool is_interactive_launch(int argc, char** argv) {
  for (int i = 1; i < argc; ++i) {
    if (strcmp(argv[i], "--data-dir") == 0 && i + 1 < argc) {
      ++i;
    } else if (!g_str_has_prefix(argv[i], "--data-dir=") &&
               strcmp(argv[i], "--software-rendering") != 0 &&
               !g_str_has_prefix(argv[i], "subnetdesk://")) {
      return false;
    }
  }
  return true;
}

static void report_core_startup_error(const std::string& error, bool interactive) {
  g_printerr("%s\n", error.c_str());
  if (interactive && gtk_init_check(nullptr, nullptr)) {
    GtkWidget* dialog = gtk_message_dialog_new(nullptr, GTK_DIALOG_MODAL,
        GTK_MESSAGE_ERROR, GTK_BUTTONS_CLOSE, "%s", "SubnetDesk could not start.");
    gtk_window_set_title(GTK_WINDOW(dialog), "SubnetDesk startup error");
    gtk_message_dialog_format_secondary_text(GTK_MESSAGE_DIALOG(dialog), "%s", error.c_str());
    gtk_dialog_run(GTK_DIALOG(dialog));
    gtk_widget_destroy(dialog);
  }
}

int main(int argc, char** argv) {
  if (argc == 2 && strcmp(argv[1], "--graphics-probe") == 0) {
    return probe_graphics_runtime();
  }
  bool check_graphics = getenv("DISPLAY") || getenv("WAYLAND_DISPLAY") || getenv("WAYLAND_SOCKET");
  bool software_rendering = false;
  for (int i = 1; i < argc; ++i) {
    if (strcmp(argv[i], "--version") == 0 || strcmp(argv[i], "--build-date") == 0) {
      check_graphics = false;
    } else if (strcmp(argv[i], "--software-rendering") == 0) {
      software_rendering = true;
    } else if (strcmp(argv[i], "--cm") == 0) {
      gIsConnectionManager = true;
    }
  }
  // Configure Mesa before the core starts worker threads or GTK loads a driver.
  if (check_graphics) {
    configure_graphics_runtime(software_rendering, argv);
  }
  // REVERTED (2026-09-12): forcing GDK_BACKEND=x11,wayland here made
  // xdotool able to find and activate the window (verified), but also
  // crashed the --server process outright on architect immediately after
  // startup, inside GTK itself:
  //   Got signal 11 and exit. stack:
  //   gtk_window_is_maximized
  //   _ZL14method_call_cbP16_FlMethodChannelP13_FlMethodCallPv
  //   g_main_context_iteration / g_application_run / main
  // i.e. a segfault inside GTK's own maximized-state query, reached via the
  // window_manager plugin's method channel, applying to every role that
  // runs through this main() (including headless --server, which still
  // spins up a GTK application loop) -- not just the user-facing main
  // window this was meant to help. A crash that breaks incoming
  // connections entirely ("No Displays") is far worse than the slow tray
  // activation this was fixing, so it's reverted rather than scoped down:
  // scoping it to skip --server etc. wouldn't rule out the same crash
  // recurring intermittently in the main window's own GTK init (this one
  // didn't reproduce on every run either). The KDE/KWin tray-activation fix
  // in src/server/dbus.rs's activate_via_kwin_script() and
  // flutter/lib/common.dart's _activateViaKWinScript() does not depend on
  // this and is unaffected by the revert. GNOME/Mutter tray activation
  // returns to its prior (slow/no-op) behavior until a safe way to make
  // the window visible to xdotool is found.
  std::string error;
  auto core_main = load_core_main(error);
  if (!core_main) {
    report_core_startup_error(error, is_interactive_launch(argc, argv));
    return EXIT_FAILURE;
  }
  if (!core_main()) return EXIT_SUCCESS;
  g_autoptr(MyApplication) app = my_application_new();
  return g_application_run(G_APPLICATION(app), argc, argv);
}

typedef struct {
  const char* mgr;
  const char* search;
} PkgMgrSearch;

const PkgMgrSearch g_mgrs[] = {
  {
    "apt",
    "apt-file search",
  },
  {
    "dnf",
    "dnf provides",
  },
  {
    "yum",
    "yum provides",
  },
  {
    "zypper",
    "zypper wp",
  },
  {
    "pacman",
    "pacman -Qo",
  },
  {
    NULL,
    NULL,
  },
};

int is_command_exists(const char* command) {
  g_autofree gchar* path = g_find_program_in_path(command);
  return path != nullptr;
}

// We do not automatically search pkg 
// as the search process can be time consuming and update may be required.
void print_help_install_pkg(const char* so)
{
  if (strcmp(so, "libnsl.so.1") == 0) {
    const char* mgr[] = {"yum", "dnf", NULL};
    const char** m = mgr;
    while (*m != NULL) {
      if (is_command_exists(*m)) {
        fprintf(stderr, "Please run \"%s install libnsl\" to install the required package.\n", *m);
        return;
      }
      m++;
    }
  }

  const PkgMgrSearch *mgr_search = g_mgrs;
  while (mgr_search->mgr != NULL) {
      if (is_command_exists(mgr_search->mgr) == 1) {
        fprintf(stderr, "Please run \"%s %s\" to search and install the pkg.\n", mgr_search->search, so);
        break;
      }
      mgr_search++;
  }
}

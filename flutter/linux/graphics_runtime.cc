#include "graphics_runtime.h"

#include <epoxy/gl.h>
#include <EGL/egl.h>
#include <EGL/eglext.h>
#include <cerrno>
#include <cstdint>
#include <cstring>
#include <dlfcn.h>
#include <gio/gio.h>
#include <gtk/gtk.h>
#include <string>
#include <sys/socket.h>
#include <unistd.h>

#ifdef GDK_WINDOWING_X11
#include <gdk/gdkx.h>
#endif
#ifdef GDK_WINDOWING_WAYLAND
#include <gdk/gdkwayland.h>
#endif

static std::string graphics_error;
static std::string software_graphics_error;
static constexpr gsize kGraphicsProbeDiagnosticLimit = 16 * 1024;

static int probe_error(const char* message) {
  g_printerr("%s\n", message);
  return 1;
}

static bool probe_offscreen_frame(int scale, GdkWindow* window = nullptr) {
  // The surfaceless renderer needs its own framebuffer and texture. A driver
  // can make the EGL context current and still fail on a window-sized allocation.
  const int width = kMainWindowWidth * scale;
  const int height = kMainWindowHeight * scale;
  GLuint texture = 0;
  glGenTextures(1, &texture);
  glBindTexture(GL_TEXTURE_2D, texture);
  glTexParameteri(GL_TEXTURE_2D, GL_TEXTURE_MIN_FILTER, GL_NEAREST);
  glTexImage2D(GL_TEXTURE_2D, 0, GL_RGBA, width, height, 0, GL_RGBA, GL_UNSIGNED_BYTE, nullptr);

  GLuint framebuffer = 0;
  glGenFramebuffers(1, &framebuffer);
  glBindFramebuffer(GL_FRAMEBUFFER, framebuffer);
  glFramebufferTexture2D(GL_FRAMEBUFFER, GL_COLOR_ATTACHMENT0, GL_TEXTURE_2D, texture, 0);

  bool ready = false;
  if (glCheckFramebufferStatus(GL_FRAMEBUFFER) == GL_FRAMEBUFFER_COMPLETE) {
    glClearColor(1.0f, 0.0f, 1.0f, 1.0f);
    glClear(GL_COLOR_BUFFER_BIT);
    GLubyte pixel[4] = {};
    glReadPixels(0, 0, 1, 1, GL_RGBA, GL_UNSIGNED_BYTE, pixel);
    ready = glGetError() == GL_NO_ERROR &&
            pixel[0] == 255 && pixel[1] == 0 && pixel[2] == 255 && pixel[3] == 255;
  }
  if (ready && window) {
    // Flutter presents the rendered texture through GDK and Cairo on the GTK view.
    glBindFramebuffer(GL_FRAMEBUFFER, 0);
    cairo_surface_t* surface = cairo_image_surface_create(
        CAIRO_FORMAT_ARGB32, kMainWindowWidth, kMainWindowHeight);
    cairo_t* canvas = cairo_create(surface);
    if (cairo_status(canvas) == CAIRO_STATUS_SUCCESS) {
      gdk_cairo_draw_from_gl(canvas, window, texture, GL_TEXTURE, scale, 0, 0, width, height);
    }
    cairo_surface_flush(surface);
    const auto* pixels = cairo_image_surface_get_data(surface);
    uint32_t pixel = 0;
    if (pixels) std::memcpy(&pixel, pixels, sizeof(pixel));
    ready = cairo_status(canvas) == CAIRO_STATUS_SUCCESS && pixel == 0xffff00ffu;
    cairo_destroy(canvas);
    cairo_surface_destroy(surface);
  }
  glDeleteFramebuffers(1, &framebuffer);
  glDeleteTextures(1, &texture);
  return ready;
}

int probe_graphics_runtime() {
  // This runs in a separate process before any Flutter renderer is created.
  alarm(5);
  g_setenv("NO_AT_BRIDGE", "1", TRUE);
  if (!gtk_init_check(nullptr, nullptr)) {
    return probe_error("Could not open the GTK display.");
  }

  void* egl_library = dlopen("libEGL.so.1", RTLD_NOW | RTLD_LOCAL);
  if (!egl_library) return probe_error(dlerror());
  if (!dlopen("libGLESv2.so.2", RTLD_NOW | RTLD_LOCAL)) {
    return probe_error(dlerror());
  }

  auto query_string = reinterpret_cast<decltype(&eglQueryString)>(
      dlsym(egl_library, "eglQueryString"));
  auto get_proc_address = reinterpret_cast<decltype(&eglGetProcAddress)>(
      dlsym(egl_library, "eglGetProcAddress"));
  auto initialize = reinterpret_cast<decltype(&eglInitialize)>(
      dlsym(egl_library, "eglInitialize"));
  auto choose_config = reinterpret_cast<decltype(&eglChooseConfig)>(
      dlsym(egl_library, "eglChooseConfig"));
  auto create_context = reinterpret_cast<decltype(&eglCreateContext)>(
      dlsym(egl_library, "eglCreateContext"));
  auto make_current = reinterpret_cast<decltype(&eglMakeCurrent)>(
      dlsym(egl_library, "eglMakeCurrent"));
  if (!query_string || !get_proc_address || !initialize || !choose_config ||
      !create_context || !make_current) {
    return probe_error("The installed EGL library is missing required entry points.");
  }

  const char* extensions = query_string(EGL_NO_DISPLAY, EGL_EXTENSIONS);
  g_auto(GStrv) extension_names = g_strsplit(extensions ? extensions : "", " ", -1);
  if (!g_strv_contains(extension_names, "EGL_EXT_platform_base")) {
    return probe_error("The EGL driver does not provide EGL_EXT_platform_base.");
  }
  auto get_platform_display = reinterpret_cast<PFNEGLGETPLATFORMDISPLAYEXTPROC>(
      get_proc_address("eglGetPlatformDisplayEXT"));
  if (!get_platform_display) {
    return probe_error("The EGL driver does not provide eglGetPlatformDisplayEXT.");
  }

  GdkDisplay* gdk_display = gdk_display_get_default();
  GdkMonitor* monitor = gdk_display_get_primary_monitor(gdk_display);
  if (!monitor && gdk_display_get_n_monitors(gdk_display) > 0) {
    monitor = gdk_display_get_monitor(gdk_display, 0);
  }
  const int scale = monitor ? gdk_monitor_get_scale_factor(monitor) : 1;
  EGLDisplay display = EGL_NO_DISPLAY;
#ifdef GDK_WINDOWING_X11
  if (GDK_IS_X11_DISPLAY(gdk_display)) {
    display = get_platform_display(EGL_PLATFORM_X11_EXT,
                                   gdk_x11_display_get_xdisplay(gdk_display), nullptr);
  }
#endif
#ifdef GDK_WINDOWING_WAYLAND
  if (GDK_IS_WAYLAND_DISPLAY(gdk_display)) {
    display = get_platform_display(EGL_PLATFORM_WAYLAND_EXT,
                                   gdk_wayland_display_get_wl_display(gdk_display), nullptr);
  }
#endif
  if (display == EGL_NO_DISPLAY || !initialize(display, nullptr, nullptr)) {
    return probe_error("The EGL driver could not initialize the desktop display.");
  }

  // Match the Flutter Linux compositor's GLES context requirements.
  const EGLint config_attributes[] = {EGL_RED_SIZE, 8, EGL_GREEN_SIZE, 8,
                                      EGL_BLUE_SIZE, 8, EGL_ALPHA_SIZE, 8,
                                      EGL_DEPTH_SIZE, 8, EGL_STENCIL_SIZE, 8, EGL_NONE};
  const EGLint context_attributes[] = {EGL_CONTEXT_CLIENT_VERSION, 2, EGL_NONE};
  EGLConfig config = nullptr;
  EGLint matches = 0;
  if (!choose_config(display, config_attributes, &config, 1, &matches) || matches == 0) {
    return probe_error("The EGL driver could not select a GLES rendering configuration.");
  }
  const EGLContext renderer = create_context(display, config, EGL_NO_CONTEXT, context_attributes);
  if (renderer == EGL_NO_CONTEXT) {
    return probe_error("The EGL driver could not create a GLES 2 rendering context.");
  }
  // Flutter shares this context with its resource and platform threads and uses
  // each context without an EGL surface.
  const EGLContext resources = create_context(display, config, renderer, context_attributes);
  const EGLContext platform = create_context(display, config, renderer, context_attributes);
  if (resources == EGL_NO_CONTEXT || platform == EGL_NO_CONTEXT) {
    return probe_error("The EGL driver could not create shared GLES rendering contexts.");
  }
  if (!make_current(display, EGL_NO_SURFACE, EGL_NO_SURFACE, renderer)) {
    return probe_error("The EGL driver could not activate a surfaceless GLES rendering context.");
  }
  if (!probe_offscreen_frame(scale)) {
    return probe_error("The EGL driver could not render an offscreen GLES frame.");
  }
  if (!make_current(display, EGL_NO_SURFACE, EGL_NO_SURFACE, resources) ||
      !make_current(display, EGL_NO_SURFACE, EGL_NO_SURFACE, platform) ||
      !make_current(display, EGL_NO_SURFACE, EGL_NO_SURFACE, EGL_NO_CONTEXT)) {
    return probe_error("The EGL driver could not activate a surfaceless GLES rendering context.");
  }

  // GTK also needs its own presentation context, which may use GLX on X11.
  GtkWidget* window = gtk_window_new(GTK_WINDOW_POPUP);
  gtk_widget_realize(window);
  GdkWindow* gdk_window = gtk_widget_get_window(window);
  g_autoptr(GError) error = nullptr;
  g_autoptr(GdkGLContext) context = gdk_window_create_gl_context(gdk_window, &error);
  bool ready = false;
  bool rendered = false;
  if (context && gdk_gl_context_realize(context, &error)) {
    gdk_gl_context_make_current(context);
    ready = gdk_gl_context_get_current() == context;
    // A GLX presentation context can be current even when its framebuffer
    // operations fail. Test it separately from the Flutter EGL renderer.
    rendered = ready && probe_offscreen_frame(gdk_window_get_scale_factor(gdk_window), gdk_window);
    gdk_gl_context_clear_current();
  }
  gtk_widget_destroy(window);
  if (!ready) {
    return probe_error(error ? error->message : "Could not create a GTK OpenGL context.");
  }
  return rendered ? 0 : probe_error("GTK could not render and composite an OpenGL frame.");
}

static bool run_probe(gchar** environment, gchar** details) {
  g_autoptr(GError) error = nullptr;
  g_autofree gchar* executable = g_file_read_link("/proc/self/exe", &error);
  if (!executable) {
    *details = g_strdup(error->message);
    return false;
  }
  const gchar* arguments[] = {executable, "--graphics-probe", nullptr};
  g_autoptr(GSubprocessLauncher) launcher = g_subprocess_launcher_new(
      static_cast<GSubprocessFlags>(G_SUBPROCESS_FLAGS_STDOUT_SILENCE |
                                    G_SUBPROCESS_FLAGS_STDERR_PIPE));
  if (environment) g_subprocess_launcher_set_environ(launcher, environment);
  g_autoptr(GSubprocess) process = g_subprocess_launcher_spawnv(launcher, arguments, &error);
  if (!process) {
    *details = g_strdup(error->message);
    return false;
  }

  // A driver can stall in a library initializer before the child sets its alarm.
  g_autoptr(GMainContext) context = g_main_context_new();
  g_autoptr(GMainLoop) loop = g_main_loop_new(context, FALSE);
  g_autoptr(GCancellable) cancellable = g_cancellable_new();
  g_autoptr(GString) diagnostic = g_string_sized_new(kGraphicsProbeDiagnosticLimit);
  struct Probe {
    GSubprocess* process;
    GMainLoop* loop;
    GCancellable* cancellable;
    GString* diagnostic;
    char buffer[4096] = {};
    GError* read_error = nullptr;
    GError* wait_error = nullptr;
    bool reading = true;
    bool waiting = true;
    bool timed_out = false;

    void finish_if_done() {
      if (!reading && !waiting) g_main_loop_quit(loop);
    }

    void read_stderr(GInputStream* stream) {
      g_input_stream_read_async(stream, buffer, sizeof(buffer), G_PRIORITY_DEFAULT,
                                cancellable, on_stderr_read, this);
    }

    static void on_stderr_read(GObject* source, GAsyncResult* result, gpointer data) {
      auto* probe = static_cast<Probe*>(data);
      auto* stream = G_INPUT_STREAM(source);
      const gssize count = g_input_stream_read_finish(stream, result, &probe->read_error);
      if (count > 0) {
        const gsize remaining = kGraphicsProbeDiagnosticLimit - probe->diagnostic->len;
        if (remaining > 0) {
          g_string_append_len(probe->diagnostic, probe->buffer,
                              static_cast<gssize>(MIN(remaining, static_cast<gsize>(count))));
        }
        // Keep draining the pipe once the diagnostic is full so the driver can exit.
        probe->read_stderr(stream);
        return;
      }
      probe->reading = false;
      probe->finish_if_done();
    }

    static void on_wait(GObject* source, GAsyncResult* result, gpointer data) {
      auto* probe = static_cast<Probe*>(data);
      g_subprocess_wait_finish(G_SUBPROCESS(source), result, &probe->wait_error);
      probe->waiting = false;
      probe->finish_if_done();
    }
  } probe{process, loop, cancellable, diagnostic};
  g_autoptr(GSource) deadline = g_timeout_source_new(5000);
  g_source_set_callback(deadline, [](gpointer data) -> gboolean {
    auto* probe = static_cast<Probe*>(data);
    probe->timed_out = true;
    g_subprocess_force_exit(probe->process);
    g_cancellable_cancel(probe->cancellable);
    return G_SOURCE_REMOVE;
  }, &probe, nullptr);
  g_source_attach(deadline, context);

  g_main_context_push_thread_default(context);
  probe.read_stderr(g_subprocess_get_stderr_pipe(process));
  g_subprocess_wait_async(process, cancellable, Probe::on_wait, &probe);
  g_main_loop_run(loop);
  g_source_destroy(deadline);
  g_main_context_pop_thread_default(context);

  g_autoptr(GError) read_error = probe.read_error;
  g_autoptr(GError) wait_error = probe.wait_error;
  if (probe.timed_out) {
    *details = g_strdup("The graphics check timed out.");
    return false;
  }
  if (wait_error || read_error) {
    *details = g_strdup(wait_error ? wait_error->message : read_error->message);
    return false;
  }
  if (g_subprocess_get_successful(process)) return true;
  const char* output = g_strstrip(diagnostic->str);
  *details = g_strdup(*output ? output : "The graphics check did not complete.");
  return false;
}

static bool same_environment(gchar** first, gchar** second) {
  for (; *first && *second; ++first, ++second) {
    if (g_strcmp0(*first, *second) != 0) return false;
  }
  return *first == *second;
}

void configure_graphics_runtime(bool software_requested, char* const argv[]) {
  // A compositor-provided connection belongs to the app. The probe cannot
  // open a second connection through this descriptor.
  const char* wayland_socket = g_getenv("WAYLAND_SOCKET");
  guint64 wayland_fd = 0;
  sockaddr_storage peer = {};
  socklen_t peer_length = sizeof(peer);
  if (wayland_socket &&
      g_ascii_string_to_unsigned(wayland_socket, 10, 0, G_MAXINT, &wayland_fd, nullptr) &&
      getpeername(static_cast<int>(wayland_fd), reinterpret_cast<sockaddr*>(&peer),
                  &peer_length) == 0 && peer.ss_family == AF_UNIX) {
    if (software_requested) g_setenv("LIBGL_ALWAYS_SOFTWARE", "1", TRUE);
    return;
  }

  g_autofree gchar* hardware_error = nullptr;
  if (!software_requested && run_probe(nullptr, &hardware_error)) return;

  g_auto(GStrv) original = g_get_environ();
  g_auto(GStrv) environment = g_strdupv(original);
  environment = g_environ_setenv(environment, "LIBGL_ALWAYS_SOFTWARE", "1", TRUE);
  const char* mesa = "/usr/share/glvnd/egl_vendor.d/50_mesa.json";
  if (g_file_test(mesa, G_FILE_TEST_IS_REGULAR)) {
    environment = g_environ_setenv(environment, "__EGL_VENDOR_LIBRARY_FILENAMES", mesa, TRUE);
  }

  g_autofree gchar* software_error = nullptr;
  g_autofree gchar* system_mesa_error = nullptr;
  g_auto(GStrv) mesa_environment = g_strdupv(environment);
  // A vendor-provided DRI search path can hide the system software driver.
  // Keep the configured path available for the next probe if this fails.
  mesa_environment = g_environ_unsetenv(mesa_environment, "LIBGL_DRIVERS_PATH");
  gchar** selected = nullptr;
  const char* x11_display = g_getenv("DISPLAY");
  if (x11_display && *x11_display) {
    // GTK can use GLX for X11 presentation independently of Flutter's EGL
    // context. Apply the Mesa fallback to both vendor selectors.
    mesa_environment = g_environ_setenv(
        mesa_environment, "__GLX_VENDOR_LIBRARY_NAME", "mesa", TRUE);
    g_auto(GStrv) names = g_listenv();
    for (gchar** name = names; *name; ++name) {
      if (g_str_has_prefix(*name, "__GLX_FORCE_VENDOR_LIBRARY_")) {
        mesa_environment = g_environ_unsetenv(mesa_environment, *name);
      }
    }
  }
  if (!same_environment(environment, mesa_environment) &&
      run_probe(mesa_environment, &system_mesa_error)) {
    selected = mesa_environment;
  }
  if (!selected && run_probe(environment, &software_error)) selected = environment;

  g_auto(GStrv) softpipe_environment = nullptr;
  g_autofree gchar* softpipe_error = nullptr;
  if (!selected && g_strcmp0(g_environ_getenv(environment, "GALLIUM_DRIVER"), "softpipe") != 0) {
    // Mesa's default software renderer uses LLVM. Try the interpreter if that
    // renderer fails, preserving the Mesa EGL and X11 GLX selections.
    softpipe_environment = g_strdupv(mesa_environment);
    softpipe_environment = g_environ_setenv(softpipe_environment, "GALLIUM_DRIVER", "softpipe", TRUE);
    if (run_probe(softpipe_environment, &softpipe_error)) selected = softpipe_environment;
  }

  if (selected) {
    if (same_environment(original, selected)) return;
    const char* renderer = selected == softpipe_environment
        ? "software OpenGL (Mesa softpipe)" : "software OpenGL";
    if (hardware_error) {
      g_printerr("SubnetDesk is using %s. Default graphics check: %s\n", renderer, hardware_error);
    } else {
      g_printerr("SubnetDesk is using %s.\n", renderer);
    }
    // Give the loader and graphics libraries the tested environment from the
    // start of the process, before they can initialize with the default driver.
    g_autoptr(GError) error = nullptr;
    g_autofree gchar* executable = g_file_read_link("/proc/self/exe", &error);
    if (executable) {
      execve(executable, argv, selected);
      software_error = g_strdup_printf("Could not restart with software OpenGL: %s", g_strerror(errno));
    } else {
      software_error = g_strdup(error->message);
    }
  }

  if (hardware_error) graphics_error = hardware_error;
  if (system_mesa_error && !selected) {
    g_autofree gchar* details = g_strdup_printf(
        "System Mesa: %s\nConfigured graphics environment: %s", system_mesa_error, software_error);
    software_graphics_error = details;
  } else {
    software_graphics_error = software_error;
  }
  if (softpipe_error) {
    software_graphics_error += std::string("\nMesa softpipe: ") + softpipe_error;
  }
  g_printerr("SubnetDesk graphics startup failed.\n");
  if (hardware_error) g_printerr("Default graphics check: %s\n", hardware_error);
  g_printerr("Software OpenGL: %s\n", software_graphics_error.c_str());
}

bool report_graphics_runtime(bool show_dialog) {
  if (software_graphics_error.empty()) return true;
  if (show_dialog) {
    GtkWidget* dialog = gtk_message_dialog_new(nullptr, GTK_DIALOG_MODAL,
        GTK_MESSAGE_ERROR, GTK_BUTTONS_CLOSE, "%s",
        "SubnetDesk could not start the graphics renderer.");
    gtk_message_dialog_format_secondary_text(GTK_MESSAGE_DIALOG(dialog),
        "Check your distribution's EGL and GLES runtime and graphics driver.\n\n%s%sSoftware OpenGL: %s",
        graphics_error.c_str(), graphics_error.empty() ? "" : "\n\n",
        software_graphics_error.c_str());
    gtk_dialog_run(GTK_DIALOG(dialog));
    gtk_widget_destroy(dialog);
  }
  return false;
}

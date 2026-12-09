#pragma once

// Matches kDesktopMainWindowSize in Flutter.
constexpr int kMainWindowWidth = 960;
constexpr int kMainWindowHeight = 640;

int probe_graphics_runtime();
void configure_graphics_runtime(bool software_requested, char* const argv[]);
bool report_graphics_runtime(bool show_dialog);

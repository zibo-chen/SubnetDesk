# Apply the Windows file-drop fixes to a build-local copy of desktop_drop 0.7.1.
function(fix_desktop_drop_paths)
  get_target_property(plugin_dir desktop_drop_plugin SOURCE_DIR)
  get_target_property(plugin_sources desktop_drop_plugin SOURCES)
  set(source "${plugin_dir}/desktop_drop_plugin.cpp")
  set_property(DIRECTORY APPEND PROPERTY CMAKE_CONFIGURE_DEPENDS "${source}")
  file(READ "${source}" original)

  string(REPLACE [=[                        TCHAR filename[MAX_PATH];
                        DragQueryFile(reinterpret_cast<HDROP>(data), i, filename, sizeof(TCHAR) * MAX_PATH);
                        std::wstring wide(filename);
                        std::string path = ws2s(wide);
                        std::cout << "done: " << path << std::endl;
                        list.push_back(flutter::EncodableValue(path));]=] [=[                        auto path = ws2s(subnetdesk::ReadDroppedPath(reinterpret_cast<HDROP>(data), i));
                        if (path.empty()) {
                            list.clear();
                            break;
                        }
                        list.emplace_back(std::move(path));]=] patched "${original}")
  if(patched STREQUAL original OR NOT "desktop_drop_plugin.cpp" IN_LIST plugin_sources)
    message(FATAL_ERROR "Review the Windows file-drop path fix for the resolved desktop_drop version.")
  endif()

  # SubnetDesk copies files across devices. Advertise that effect during hover.
  string(REPLACE [=[        POINT point = {pt.x, pt.y};]=] [=[        *pdwEffect &= DROPEFFECT_COPY;
        POINT point = {pt.x, pt.y};]=] copy_only "${patched}")
  # Send the release position before the file list. Dart's performOperation
  # consumes the most recent coordinates received on this method channel.
  string(REPLACE [=[        channel_->InvokeMethod("performOperation", std::make_unique<flutter::EncodableValue>(list));]=] [=[        if (list.empty() || (*pdwEffect & DROPEFFECT_COPY) == 0) {
            *pdwEffect = DROPEFFECT_NONE;
            return DragLeave();
        }
        DragOver(grfKeyState, pt, pdwEffect);
        channel_->InvokeMethod("performOperation", std::make_unique<flutter::EncodableValue>(list));]=] completed "${copy_only}")
  if(copy_only STREQUAL patched OR completed STREQUAL copy_only)
    message(FATAL_ERROR "Review the Windows file-drop position and copy effect for the resolved desktop_drop version.")
  endif()

  set(output "${CMAKE_CURRENT_BINARY_DIR}/desktop_drop_plugin.cpp")
  file(WRITE "${output}" "#include \"desktop_drop_paths.h\"\n${completed}")
  list(REMOVE_ITEM plugin_sources "desktop_drop_plugin.cpp")
  set_property(TARGET desktop_drop_plugin PROPERTY SOURCES ${plugin_sources} "${output}")
  target_include_directories(desktop_drop_plugin PRIVATE "${plugin_dir}" "${CMAKE_CURRENT_LIST_DIR}")
endfunction()

fix_desktop_drop_paths()

if(COMMAND set_obs_core_modules)
  set_obs_core_modules()
endif()

# obs64.exe itself is now built as native Rust crate replaykit-process-host (xtask/src/process_host.rs);
# the patched obs-browser DLL still reads the replaykit folder and role host stop file from the generated header.
target_include_directories(obs-browser PRIVATE "${REPLAYKIT_GENERATED_DIR}")

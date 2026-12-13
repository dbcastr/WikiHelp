# Included into whisper.cpp's CMake build through CMAKE_PROJECT_INCLUDE (whisper-rs-sys forwards
# every CMAKE_* environment variable as a -D define).
#
# ggml-vulkan builds its shader generator as an ExternalProject whose default folder,
# <build>/ggml/src/ggml-vulkan/vulkan-shaders-gen-prefix/src/vulkan-shaders-gen-build, pushes
# CMake's compiler-check objects past Windows' 260-character path limit under a cargo target
# folder (cl.exe then fails with C1083 "Cannot open compiler generated file"). EP_BASE is an
# inherited directory property, so setting it here moves that sub-build to <build>/ep/Build/...
set_property(DIRECTORY PROPERTY EP_BASE "${CMAKE_BINARY_DIR}/ep")

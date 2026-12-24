# libopus (BSD-3-Clause), from its release and checked against its published
# SHA-256: Hermes has no WebAssembly, so the web client's decoder cannot run.
cmake_minimum_required(VERSION 3.22)
project(trunker_opus C CXX)

include(FetchContent)
set(OPUS_INSTALL_PKG_CONFIG_MODULE OFF CACHE BOOL "" FORCE)
set(OPUS_INSTALL_CMAKE_CONFIG_MODULE OFF CACHE BOOL "" FORCE)
FetchContent_Declare(opus
  URL https://downloads.xiph.org/releases/opus/opus-1.6.1.tar.gz
  URL_HASH SHA256=6ffcb593207be92584df15b32466ed64bbec99109f007c82205f0194572411a1)
FetchContent_MakeAvailable(opus)

add_library(trunker_opus SHARED opus_jni.cpp)
target_link_libraries(trunker_opus PRIVATE opus)
target_link_options(trunker_opus PRIVATE "-Wl,-z,max-page-size=16384")

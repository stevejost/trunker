#!/usr/bin/env bash
# Build OP25 (boatbod) for the trunker benchmark (#160), out of tree, without
# installing anything system-wide.
#
# Usage: op25_build.sh <op25 git source (path or URL)> <commit> <dest dir>
#   e.g. op25_build.sh https://github.com/boatbod/op25 87fb375 ~/bench-tools/op25
#
# Produces <dest>/src (clone), <dest>/build, <dest>/install. Run OP25 with
#   PYTHONPATH=<dest>/install/lib/python3.X/site-packages
#   LD_LIBRARY_PATH=<dest>/install/lib/x86_64-linux-gnu
# (op25_run.py sets both from --op25-prefix <dest>/install).
#
# Build dependencies (Ubuntu 26.04, all were already present here): gnuradio-dev,
# gr-osmosdr, cmake, pybind11-dev, python3-pybind11, libsndfile1-dev,
# libspdlog-dev, libitpp-dev, libpcap-dev, liborc-0.4-dev, libvolk-dev,
# libboost-dev, python3-numpy.
#
# The only change to OP25 is build-system only: CMake 4 refuses
# cmake_policy(SET CMP0026 OLD) and CMP0045 OLD in the top-level
# CMakeLists.txt, so those two lines are commented out. No decoder code changes.
set -euo pipefail

src_repo="$1"
commit="$2"
dest="$3"

mkdir -p "$dest"
git clone -q "$src_repo" "$dest/src"
git -C "$dest/src" checkout -q "$commit"
sed -i -e 's/^cmake_policy(SET CMP0026 OLD)/#&  (bench build: removed for CMake 4)/' \
       -e 's/^cmake_policy(SET CMP0045 OLD)/#&  (bench build: removed for CMake 4)/' \
       "$dest/src/CMakeLists.txt"
mkdir -p "$dest/build"
cmake -S "$dest/src" -B "$dest/build" \
      -DCMAKE_INSTALL_PREFIX="$dest/install" \
      -DCMAKE_BUILD_TYPE=Release \
      -DCMAKE_POLICY_VERSION_MINIMUM=3.5
make -C "$dest/build" -j"$(nproc)"
make -C "$dest/build" install

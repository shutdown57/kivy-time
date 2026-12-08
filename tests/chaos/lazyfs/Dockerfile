# LazyFS (FUSE; keeps unsynced writes in its own cache and can drop them,
# like a power loss). Arch base: the host's glibc `kivy-time` binary runs here.
FROM archlinux:latest
RUN pacman -Syu --noconfirm --needed base-devel cmake fuse3 git python && pacman -Scc --noconfirm
# CMake 4 refuses the bundled toml11's cmake_minimum_required < 3.5.
ENV CMAKE_POLICY_VERSION_MINIMUM=3.5
RUN git clone --depth 1 --branch 0.3.1 https://github.com/dsrhaslab/lazyfs /opt/lazyfs \
 && cd /opt/lazyfs/libs/libpcache && ./build.sh \
 && cd /opt/lazyfs/lazyfs && ./build.sh \
 && echo user_allow_other >> /etc/fuse.conf

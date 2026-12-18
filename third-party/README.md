# Third-party notices

Super Booster 3 for Windows is a native Rust program. It ships as two executables, `super_booster.exe` and `super_booster_update_helper.exe`, and loads no third-party DLLs. Everything listed here is compiled into those two files.

## Slint

The user interface is built with [Slint](https://slint.dev), Copyright (C) SixtyFPS GmbH. Super Booster uses Slint under the Slint Royalty-free Desktop, Mobile, and Web Applications License. Its terms are in `LicenseRef-Slint-Royalty-free-2.0.md` in the Slint crate folders under [crates](crates/), for example `crates/slint-1.19.1`. As those terms require, the About section of the Settings page shows the Slint attribution widget.

## Rust crates

The [crates index](crates/README.md) lists every crate compiled into this build, with its version, license and source repository. Each crate's own license and notice files are in a folder named after it in [crates](crates/). Most crates are available under the MIT License or the Apache License 2.0. Where a crate offers a choice, Super Booster uses it under the MIT License.

The Rust standard library is available under the [MIT](Rust-LICENSE-MIT.txt) or [Apache License 2.0](Rust-LICENSE-APACHE.txt). See the [Rust source](https://github.com/rust-lang/rust) for additional notices.

## MinGW-w64 and GCC runtime

The `x86_64-pc-windows-gnu` Rust target statically links startup code from the MinGW-w64 runtime and parts of the GCC support library. The GCC library is distributed under GPL version 3 with the [GCC Runtime Library Exception version 3.1](mingw/GCC-Runtime-Library-Exception-3.1.txt). The MinGW-w64 runtime and winpthreads carry their own [runtime notices](mingw/MinGW-w64-runtime.txt) and [winpthreads license](mingw/winpthreads-COPYING.txt).

## Earlier versions

Super Booster 2.x was built with Qt 6.8.3 under the GNU Lesser General Public License version 3. The [LGPL version 3](LGPL-3.0.txt) and [GPL version 3](GPL-3.0.txt) texts and the Qt build metadata in [qt](qt/) remain in this repository for those releases. Version 3 contains no Qt code.

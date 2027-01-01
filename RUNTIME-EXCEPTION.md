# Codira Runtime Exception, version 1.0

Copyright (c) 2027 Omnira CJSC. All rights reserved.

This is an additional permission under section 7 of the GNU Affero General
Public License, version 3 ("AGPL"). It applies to the Runtime Material below,
which is distributed under the AGPL ([LICENSE](LICENSE)) together with this
exception.

A program built with Codira contains or loads Codira's runtime and standard
library. This exception is what lets that program use a licence of your choice.

## 1. Definitions

**Runtime Material** is:

- (a) these files and directories:
  - `std/`
  - `c/`
  - `cpp/`
  - `bindings/`
  - `crates/codira_abi/`
  - `crates/codira_ai/`
  - `crates/codira_capi_utils/`
  - `crates/codira_certificate/`
  - `crates/codira_db/`
  - `crates/codira_launcher/`
  - `crates/codira_libloader/`
  - `crates/codira_memory/`
  - `crates/codira_nano/`
  - `crates/codira_paths/`
  - `crates/codira_project/`
  - `crates/codira_runtime/`
  - `crates/codira_runtime_capi/`
  - `crates/codira_smt/`
  - `crates/codira_update/`
  - `crates/codira_web/`
  - `crates/codira/src/bin/codira-launcher.rs`
  - `crates/codira/src/ops/bindgen/host.c`
  - `crates/codira/src/ops/bindgen/node_prelude.c`
- (b) whatever else of the Codira compiler and tools they copy or generate into
  their output, such as compiled code, bindings, declarations and glue.

**Your Program** is a program or library that is written in Codira, or that
hosts or calls code written in Codira, and that uses Runtime Material to do so.
A modified version of the Codira compiler or its tools is not Your Program.

## 2. Permission

You may convey Your Program together with Runtime Material, in source or object
form, and let users interact with it over a network, under terms of your choice.
The AGPL, including its section 13, does not apply to Your Program, nor to
unmodified Runtime Material that is part of it.

## 3. Modified Runtime Material

If you modify Runtime Material and convey it, or let users interact with it over
a network, the AGPL still applies to the modified Runtime Material: you must
offer its source under the AGPL with this exception. That does not extend to the
rest of Your Program.

## 4. What this does not change

- Your own source code, and the parts of the compiler's output that come from
  it, are yours.
- The compiler and tools themselves stay under the AGPL without this exception.
- Third-party work keeps its own terms ([NOTICE](NOTICE)). A program that
  contains it must still meet them, for example by including their notices.
- As section 7 of the AGPL allows, you may remove this exception from a copy
  you convey. That takes nothing from those who already have it.

# Windows process security environment ABI

The FlatBuffers schema and generated Rust bindings come from Microsoft MXC,
revision `6cc87651b94cc3efe134de42100e236a8ce9633a`, under the included MIT license.

Source: <https://github.com/microsoft/mxc/tree/6cc87651b94cc3efe134de42100e236a8ce9633a/src/mxc-sdk/src/core/process_security_environment_spec>

The schema is `external/windows-sdk/ProcessSecurityEnvironment.fbs` in that
revision. Its generated bindings use FlatBuffers 25.12.19. Keep this native OS
ABI separate from the AROS Run/Execution protocol; it does not own any job state.

The linked FlatBuffers Rust runtime, version 25.12.19, is copyright 2018 Google
Inc. All rights reserved. Its Apache 2.0 license is included as
`FlatBuffers-LICENSE.txt`, copied from
<https://github.com/google/flatbuffers/blob/v25.12.19/LICENSE>.
Windows Runtime archives retain these notices under `licenses/windows-psec/`.

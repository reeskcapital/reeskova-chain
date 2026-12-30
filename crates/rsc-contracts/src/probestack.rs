//! Sonda de pila que Wasmer 5 todavía pide al enlazar.
//!
//! `wasmer-vm` 5.0.6 declara `extern "C" { fn __rust_probestack(); }` en
//! x86_64 Linux. Desde Rust 1.89 el compilador ya no exporta ese nombre, y el
//! enlace de `rsc-node` termina con `undefined symbol: __rust_probestack`.
//! Esta es la misma sonda de `compiler-builtins`, con la ABI que LLVM espera:
//! el tamaño del marco entra en `%rax`, y al volver `%rsp` y `%rax` quedan
//! como estaban. En Windows Wasmer usa `__chkstk`, así que este módulo no
//! entra ahí.

#![cfg(all(
    target_arch = "x86_64",
    not(any(windows, target_os = "cygwin")),
    not(all(target_env = "sgx", target_vendor = "fortanix"))
))]
#![allow(unsafe_code)]

core::arch::global_asm!(
    "
    .pushsection .text.__rust_probestack
    .globl __rust_probestack
    .type  __rust_probestack, @function
    .hidden __rust_probestack
__rust_probestack:
    .cfi_startproc
    pushq  %rbp
    .cfi_adjust_cfa_offset 8
    .cfi_offset %rbp, -16
    movq   %rsp, %rbp
    .cfi_def_cfa_register %rbp

    mov    %rax,%r11

    cmp    $0x1000,%r11
    jna    3f
2:
    sub    $0x1000,%rsp
    test   %rsp,8(%rsp)
    sub    $0x1000,%r11
    cmp    $0x1000,%r11
    ja     2b

3:
    sub    %r11,%rsp
    test   %rsp,8(%rsp)

    add    %rax,%rsp

    leave
    .cfi_def_cfa_register %rsp
    .cfi_adjust_cfa_offset -8
    ret
    .cfi_endproc
    .size __rust_probestack, . - __rust_probestack
    .popsection
    ",
    options(att_syntax)
);

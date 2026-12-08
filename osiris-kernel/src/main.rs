// osiris/src/main.rs
#![no_std]
#![no_main]
#![feature(alloc_error_handler)] // на свежем Rust может быть не нужна — смотри подсказку компилятора

extern crate alloc;
mod allocator;

use alloc::{boxed::Box, string::String, vec::Vec};
use core::panic::PanicInfo;

/// Заголовок ядра, который читает osiris-bootloader из первого сектора
#[repr(C)]
pub struct KernelHeader {
    pub magic: u32,
    pub size: u32,
    /// Адрес точки входа. Указатель на функцию: в const он разрешён,
    /// а вот каст указателя в число — нет.
    pub entry_point: unsafe extern "C" fn() -> !,
}

#[used]                     // LLVM не выбросит
#[allow(dead_code)]
#[link_section = ".header"]
static HEADER: KernelHeader = KernelHeader {
    magic: 0x5349524F,
    size: 0,
    entry_point: _start,
};


#[no_mangle]
pub extern "C" fn _start() -> ! {
    // 15b: куча — ДО любых Box/Vec/String
    allocator::init_heap();

    // очистка экрана
    let vga = 0xb8000 as *mut u8;
    for i in 0..(80 * 25) {
        unsafe {
            *vga.offset(i as isize * 2) = b' ';
            *vga.offset(i as isize * 2 + 1) = 0x07;
        }
    }

    // --- тесты этапа 15b ---
    let ok = tests_15b();
    let msg: &[u8] = if ok { b"15b: kucha 3/3 OK" } else { b"15b: FAIL" };
    let color = if ok { 0x0A } else { 0x4C };
    for (i, &byte) in msg.iter().enumerate() {
        unsafe {
            *vga.offset(i as isize * 2) = byte;
            *vga.offset(i as isize * 2 + 1) = color;
        }
    }

    loop {
        unsafe { core::arch::asm!("hlt", options(nomem, nostack)) }
    }
}

fn tests_15b() -> bool {
    // 1) Box
    let b = Box::new(42u64);
    if *b != 42 { return false; }

    // 2) Vec на 500 элементов
    let mut v: Vec<u64> = Vec::new();
    for i in 0..500u64 { v.push(i * 2); }
    if v[499] != 998 { return false; }

    // 3) String
    let mut s = String::new();
    s.push_str("osiris ");
    s.push_str("15b");
    if s.as_str() != "osiris 15b" { return false; }

    true
}

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    let vga = 0xb8000 as *mut u8;
    let error_msg = b"KERNEL PANIC!";
    for (i, &byte) in error_msg.iter().enumerate() {
        unsafe {
            *vga.offset(i as isize * 2) = byte;
            *vga.offset(i as isize * 2 + 1) = 0x4F;
        }
    }
    loop {
        unsafe { core::arch::asm!("hlt", options(nomem, nostack)) }
    }
}
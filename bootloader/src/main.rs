// bootloader/src/main.rs
// загрузчик
// bootloader/src/main.rs
#![no_std]
#![no_main]

use core::panic::PanicInfo;

#[cfg(target_arch = "x86_64")]
mod x86;   // bootloader/src/x86.rs — long-mode часть загрузчика
#[cfg(target_arch = "e2k")]
mod e2k;   // заглушка до форк-тулчейна

#[panic_handler]
fn panic(_info: &PanicInfo) -> ! {
    unsafe { halt() }
}

unsafe fn halt() -> ! {
    loop {
        #[cfg(target_arch = "x86_64")]
        core::arch::asm!("hlt", options(nomem, nostack));

        // e2k: asm! появится только с форком; пока ветка мертва
    }
}

#[no_mangle]
pub extern "C" fn _start() -> ! {
    #[cfg(target_arch = "x86_64")]
    x86::boot();

    #[cfg(target_arch = "e2k")]
    e2k::boot();
}
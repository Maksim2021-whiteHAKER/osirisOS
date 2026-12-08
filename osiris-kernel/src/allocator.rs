// osiris-kernel/src/allocator.rs
use alloc::alloc::{GlobalAlloc, Layout};
use core::ptr::{addr_of_mut, null_mut};

pub const HEAP_SIZE: usize = 64 * 1024;

static mut HEAP: [u8; HEAP_SIZE] = [0; HEAP_SIZE]; // куча в .bss ядра

/// GlobalAlloc принимает &self, а аллокатору нужно &mut self — поэтому Mutex-обёртка.
pub struct Locked<A> {
    inner: spin::Mutex<A>,
}

impl<A> Locked<A> {
    pub const fn new(inner: A) -> Self {
        Locked { inner: spin::Mutex::new(inner) }
    }
    pub fn lock(&self) -> spin::MutexGuard<'_, A> {
        self.inner.lock()
    }
}

pub struct BumpAllocator {
    heap_start: usize,
    heap_end: usize,
    next: usize,
    allocations: usize,
}

impl BumpAllocator {
    pub const fn new() -> Self {
        BumpAllocator { heap_start: 0, heap_end: 0, next: 0, allocations: 0 }
    }

    /// Вызывать ровно один раз, до первого alloc.
    pub unsafe fn init(&mut self, heap_start: usize, heap_size: usize) {
        self.heap_start = heap_start;
        self.heap_end = heap_start + heap_size;
        self.next = heap_start;
    }

    fn align_up(addr: usize, align: usize) -> usize {
        (addr + align - 1) & !(align - 1) // align — степень двойки, Layout это гарантирует
    }

    fn alloc(&mut self, layout: Layout) -> *mut u8 {
        let alloc_start = Self::align_up(self.next, layout.align());
        match alloc_start.checked_add(layout.size()) {
            Some(alloc_end) if alloc_end <= self.heap_end => {
                self.next = alloc_end;
                self.allocations += 1;
                alloc_start as *mut u8
            }
            _ => null_mut(), // места нет — OOM
        }
    }

    fn dealloc(&mut self, _ptr: *mut u8, _layout: Layout) {
        // 15b: память не возвращается — bump только растёт. В 15c — linked list.
    }
}

#[global_allocator]
static ALLOCATOR: Locked<BumpAllocator> = Locked::new(BumpAllocator::new());

pub fn init_heap() {
    let heap_addr = addr_of_mut!(HEAP) as usize;
    unsafe { ALLOCATOR.lock().init(heap_addr, HEAP_SIZE) };
}

#[alloc_error_handler]
fn alloc_error_handler(layout: Layout) -> ! {
    panic!("alloc error: {:?}", layout)
}

unsafe impl GlobalAlloc for Locked<BumpAllocator> {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        self.lock().alloc(layout)
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        self.lock().dealloc(ptr, layout)
    }
}

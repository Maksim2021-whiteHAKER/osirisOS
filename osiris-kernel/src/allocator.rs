// ============================================================
// allocator.rs - куча ядра OSIRIS, этап 15c
// Free-list аллокатор: односвязный список ВСЕХ блоков,
// упорядоченный по адресам.
//
// Раскладка блока:
//   [ заголовок 24 байта ][ данные блока ... ]
//   magic u32 | flags u32 | size usize | next usize
//   flags bit0 = 1 -> блок свободен
//   next - смещение заголовка следующего блока от начала кучи,
//          0 = последний блок (смещение 0 - сам первый блок,
//          поэтому 0 безопасен как признак конца списка)
//
// - kmalloc: первый подходящий блок (first fit); если остаток
//   достаточен - блок делится
// - kfree:   проверка magic, защита от двойного free,
//   слияние с соседями (вперёд и назад)
// - #[global_allocator]: Box/Vec/String идут через тот же
//   kmalloc/kfree (в 15b free был no-op, теперь настоящий)
// - статистика: heap_start, heap_size, heap_free, heap_allocations
//
// Только core:: - годится для no_std-ядра.
// ============================================================

use core::alloc::{GlobalAlloc, Layout};
use core::mem::size_of;
use core::ptr::null_mut;

pub const HEAP_MAGIC: u32 = 0x3152484F; // "OHR1" - метка живого заголовка

const FLAG_FREE: u32 = 1;
pub const HEADER_SIZE: usize = 24;
const ALIGN: usize = 8;
const MIN_SPLIT: usize = HEADER_SIZE + 16; // меньше остатка не делим
const NO_PREV: usize = usize::MAX;

const _: () = assert!(size_of::<Header>() == HEADER_SIZE);

#[repr(C)]
struct Header {
    magic: u32,
    flags: u32,
    size: usize, // размер ПОЛЕЗНОЙ части блока
    next: usize, // смещение следующего блока от HEAP_BASE; 0 = конец
}

// --- параметры кучи (СВЕРЬ с 15b!) ---
// Требования: base % 8 == 0; регион не пересекается с ядром
// (0x20000 + до 128 КБ лимита = до 0x40000), page tables
// (0x12000-0x14000) и VGA (0xb8000). 0x50000..0x60000 - свободно.
const HEAP_ADDR: usize = 0x5_0000;
const HEAP_LEN: usize = 64 * 1024;

static mut HEAP_BASE: usize = 0;
static mut HEAP_TOTAL: usize = 0;
static mut ALLOCS: usize = 0;

// --- внутренние помощники ---

unsafe fn hdr(off: usize) -> *mut Header {
    let base = unsafe { HEAP_BASE };
    (base + off) as *mut Header
}

fn align_up(n: usize) -> usize {
    (n + ALIGN - 1) & !(ALIGN - 1)
}

// --- инициализация ---

/// base должен быть выровнен на 8; size >= 40.
/// Повторный вызов полностью пересоздаёт кучу.
pub fn init(base: usize, size: usize) {
    unsafe {
        HEAP_BASE = 0;
        HEAP_TOTAL = 0;
        ALLOCS = 0;
        if base % ALIGN != 0 || size < MIN_SPLIT {
            return;
        }
        HEAP_BASE = base;
        HEAP_TOTAL = size;
        let h = hdr(0);
        (*h).magic = HEAP_MAGIC;
        (*h).flags = FLAG_FREE;
        (*h).size = size - HEADER_SIZE;
        (*h).next = 0;
    }
}

/// Точка инициализации из main.rs (тот же интерфейс, что в 15b).
pub fn init_heap() {
    init(HEAP_ADDR, HEAP_LEN);
}

// --- выделение ---

/// Возвращает указатель на 8-байтно выровненную область size байт
/// (память НЕ обнулена) или null, если места нет.
pub unsafe fn kmalloc(size: usize) -> *mut u8 {
    unsafe {
        let base = HEAP_BASE;
        let total = HEAP_TOTAL;
        if base == 0 || size == 0 || size > total {
            return null_mut();
        }
        let need = align_up(size);
        let mut off = 0usize;
        loop {
            let h = hdr(off);
            if (*h).magic != HEAP_MAGIC {
                // цепочка заголовков повреждена - отказ без падения
                return null_mut();
            }
            if (*h).flags & FLAG_FREE != 0 && (*h).size >= need {
                if (*h).size >= need + MIN_SPLIT {
                    // делим: [занят need][свободный остаток]
                    let rem_off = off + HEADER_SIZE + need;
                    let r = hdr(rem_off);
                    (*r).magic = HEAP_MAGIC;
                    (*r).flags = FLAG_FREE;
                    (*r).size = (*h).size - need - HEADER_SIZE;
                    (*r).next = (*h).next;
                    (*h).next = rem_off;
                    (*h).size = need;
                }
                (*h).flags &= !FLAG_FREE;
                ALLOCS += 1;
                return (base + off + HEADER_SIZE) as *mut u8;
            }
            let nx = (*h).next;
            if nx == 0 {
                return null_mut();
            }
            off = nx;
        }
    }
}

// --- освобождение ---

/// Освобождает блок по указателю данных. Возвращает true, если
/// блок действительно был занят и освобождён.
/// false: null, чужой адрес, двойной free, повреждённый magic.
pub unsafe fn kfree(ptr: *mut u8) -> bool {
    unsafe {
        let base = HEAP_BASE;
        let total = HEAP_TOTAL;
        if base == 0 || ptr.is_null() {
            return false;
        }
        let p = ptr as usize;
        if p < base + HEADER_SIZE || p >= base + total {
            return false;
        }
        let mut off = 0usize;
        let mut prev_off = NO_PREV;
        loop {
            let h = hdr(off);
            if (*h).magic != HEAP_MAGIC {
                return false;
            }
            if base + off + HEADER_SIZE == p {
                if (*h).flags & FLAG_FREE != 0 {
                    return false; // двойной free
                }
                (*h).flags |= FLAG_FREE;
                if ALLOCS > 0 {
                    ALLOCS -= 1;
                }
                // слияние вперёд: следующий блок свободен -> поглощаем
                let nx = (*h).next;
                if nx != 0 {
                    let n = hdr(nx);
                    if (*n).magic == HEAP_MAGIC && (*n).flags & FLAG_FREE != 0 {
                        (*h).size += HEADER_SIZE + (*n).size;
                        (*h).next = (*n).next;
                    }
                }
                // слияние назад: предыдущий блок свободен -> он поглощает нас
                if prev_off != NO_PREV {
                    let pr = hdr(prev_off);
                    if (*pr).magic == HEAP_MAGIC && (*pr).flags & FLAG_FREE != 0 {
                        (*pr).size += HEADER_SIZE + (*h).size;
                        (*pr).next = (*h).next;
                    }
                }
                return true;
            }
            let nx = (*h).next;
            if nx == 0 {
                return false; // адрес не совпал ни с одним блоком
            }
            prev_off = off;
            off = nx;
        }
    }
}

// --- статистика для отладочной панели ---

#[allow(dead_code)]
pub fn heap_start() -> usize {
    unsafe { HEAP_BASE }
}

pub fn heap_size() -> usize {
    unsafe { HEAP_TOTAL }
}

pub fn heap_allocations() -> usize {
    unsafe { ALLOCS }
}

/// Суммарный полезный размер свободных блоков (с учётом фрагментации).
pub fn heap_free() -> usize {
    unsafe {
        if HEAP_BASE == 0 {
            return 0;
        }
        let mut sum = 0usize;
        let mut off = 0usize;
        loop {
            let h = hdr(off);
            if (*h).magic != HEAP_MAGIC {
                break;
            }
            if (*h).flags & FLAG_FREE != 0 {
                sum += (*h).size;
            }
            let nx = (*h).next;
            if nx == 0 {
                break;
            }
            off = nx;
        }
        sum
    }
}

// ============================================================
// Мост в alloc-крейт: Box/Vec/String идут через тот же
// kmalloc/kfree. Поддерживаемое выравнивание - 8 (хватает
// для всех типов ядра: Box<u32>, Vec<u8>, String, ...).
// ============================================================

pub struct OsirisHeap;

#[global_allocator]
static GLOBAL_HEAP: OsirisHeap = OsirisHeap;

unsafe impl GlobalAlloc for OsirisHeap {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        // ZST-запросы (size == 0) обязаны вернуть НЕ-null dangling
        if layout.size() == 0 {
            return layout.align() as *mut u8;
        }
        // выравнивание больше 8 не поддерживаем: честный null (OOM)
        // вместо тихого UB
        if layout.align() > ALIGN {
            return null_mut();
        }
        unsafe { kmalloc(layout.size()) }
    }

    unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
        if layout.size() == 0 || ptr.is_null() {
            return;
        }
        unsafe { kfree(ptr) };
    }
}

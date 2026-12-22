use core::fmt::Write;
use core::panic::PanicInfo;

use panic_record::{COMPLETE_LINE, write_record};
use wost::arch::current::{cpu, task};

use crate::{crash, dev, theme, thread};

#[panic_handler]
fn panic(info: &PanicInfo<'_>) -> ! {
    wost::panic::terminate(info, report)
}

fn report(info: &PanicInfo<'_>) -> ! {
    let thread = if !task::has_thread() {
        "a parked processor"
    } else {
        thread::current_name()
    };
    // A second fault while storing ends the report, so what serial can show goes out first.
    dev::try_with_uart(|uart| {
        let _ = write_record(uart, thread, info);
    });
    crash::record(thread, info);
    dev::try_with_uart(|uart| {
        let _ = writeln!(uart, "{COMPLETE_LINE}");
    });

    dev::try_with_console(|console| {
        console.reset(theme::PANIC);
        console.write_line("");
        console.write_line("  KERNEL PANIC");
        console.write_line("");
        let _ = writeln!(console, "  thread '{thread}'");
        let _ = writeln!(console, "  {info}");
    });

    cpu::halt_forever();
}

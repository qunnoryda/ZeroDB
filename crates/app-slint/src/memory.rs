//! Память, пока окна не видно: окно свёрнуто или спрятано в трей — через полсекунды
//! процесс отдаёт системе свой рабочий набор (`EmptyWorkingSet`, как браузеры для фоновых вкладок).
//! В Диспетчере задач «Память» падает до нескольких МиБ; нужные страницы (звук, ядро) система
//! вернёт сама при обращении. Особенно заметно при отрисовке видеокартой: её драйвер держит
//! в процессе ~100 МиБ, которые в фоне не нужны.

use std::time::Duration;

/// Пауза перед сбросом: быстрое «свернул — развернул» не должно платить за подкачку страниц.
const DELAY: Duration = Duration::from_millis(500);
/// Второй сброс: первый приходится на конец анимации сворачивания, и драйвер видеокарты с ядром
/// после него ещё успевают вернуть часть страниц.
const AGAIN: Duration = Duration::from_millis(2000);

/// Через `DELAY` и ещё раз через `AGAIN` сбрасывает рабочий набор, если `still_hidden()` всё ещё верно.
pub fn trim_later(still_hidden: impl Fn() -> bool + 'static) {
    slint::Timer::single_shot(DELAY, move || {
        if !still_hidden() {
            return;
        }
        trim();
        slint::Timer::single_shot(AGAIN, move || {
            if still_hidden() {
                trim();
            }
        });
    });
}

#[cfg(windows)]
fn trim() {
    use windows_sys::Win32::System::ProcessStatus::K32EmptyWorkingSet;
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    // SAFETY: псевдодескриптор своего процесса, вызов без указателей.
    if unsafe { K32EmptyWorkingSet(GetCurrentProcess()) } == 0 {
        log::debug!("рабочий набор не сброшен");
    }
}

#[cfg(not(windows))]
fn trim() {}

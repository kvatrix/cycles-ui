# cycles-ui

Библиотека для Windows x64. Разметку и стили задаёт приложение, события обрабатывает Rust. HTML разбирает Blitz, CSS — Stylo, раскладку считает Taffy. Vello CPU рисует кадр, DirectWrite работает со шрифтами. Результат можно прочитать как RGBA или вывести в Direct3D 11.

## Запуск примера

Нужны Rust stable с `x86_64-pc-windows-msvc` (от 1.96), Visual Studio Build Tools с C++ и Windows SDK, Python 3 для сборки Stylo. Проверено с Rust 1.100 и Python 3.11. При первом запуске Cargo скачает зависимости из crates.io.

```powershell
gh repo clone kvatrix/cycles-ui
cd cycles-ui
# Если python.exe отсутствует в PATH:
# $env:PYTHON3 = (py -3.11 -c "import sys; print(sys.executable)")
cargo run --locked --example window
```

Введите имя и нажмите **Say hello**. Разметка со стилями — [window.html](examples/window.html), окно Win32 и обработчик кнопки — [window.rs](examples/window.rs). В примере для вывода используется GDI. После изменения HTML перезапустите `cargo run`: файл встроен через `include_str!`.

## Подключение

Доступ к приватному репозиторию нужен и для скачивания зависимости. Для Git с настроенным входом в GitHub можно включить `CARGO_NET_GIT_FETCH_WITH_CLI=true`.

```toml
[dependencies]
cycles-ui = { git = "https://github.com/kvatrix/cycles-ui.git", tag = "v0.1.0" }
# Либо для локальной копии рядом с приложением:
# cycles-ui = { path = "../cycles-ui" }
```

```rust
use cycles_ui::Surface;
use std::time::Duration;

fn main() {
    let mut ui = Surface::new("<button id='save'>Save</button>", 640, 360);
    let (x, y) = ui.center_of("#save").unwrap();
    ui.pointer_down(x, y);
    if let Some(id) = ui.pointer_up(x, y) {
        ui.dom().set_text(id, "Saved");
    }
    ui.advance(Duration::from_millis(16));
    ui.draw();
    assert_eq!(ui.pixels().len(), 640 * 360 * 4);
}
```

## Интерфейс приложения

- `Surface::new(html, width, height)` создаёт документ. Используйте доверенную разметку, встроенные стили и `data:` для картинок. Движок не выполняет JavaScript и не загружает страницы по HTTP. Поддержка CSS зависит от Blitz и Taffy.
- `dom()` открывает [операции с DOM](src/dom.rs): `q`, `qa`, `set_text`, `set_html`, `set_style`, `toggle_class`, `input_value`, `set_select_index`, `set_range_value`. После замены разметки заново находите элементы по селектору. Пользовательский текст передавайте в `set_text`.
- Передавайте `pointer_move`, `pointer_down`, `pointer_up` в координатах поверхности. Кнопки и элементы с `data-action` возвращают `NodeId` при активации. Читайте `ui.dom().attr(id,"data-action")`. `wheel(x,y,notches)` прокручивает контейнеры `overflow:auto/scroll`, положительное значение — вверх.
- `key(&KeyEvent, down)` принимает DOM-имена клавиш и модификаторы. `Tab` и `Shift+Tab` меняют фокус, стрелки управляют `range` и `select`. Всплывающий список и сложные составные виджеты реализует приложение. Для вставки из Windows вызовите `ui.clipboard.use_system()`; по умолчанию буфер локальный. При потере фокуса вызывайте `blur()`.
- `advance(start.elapsed())` принимает время от создания документа. Вызывайте после событий, изменений DOM и `resize`, а также пока `is_animating()` истинно. `draw()` обновляет кеш. `pixels()` даёт premultiplied RGBA; `paint()` — отдельный буфер с прямой альфой и описания областей размытия фона.
- Для D3D11 храните `Shown::default()` между кадрами, вызывайте `ui.present(&mut shown)`, `renderer.upload(&mut shown)?`, `renderer.draw(&target, &shown.backdrops, (0,0))?`. `Renderer::new(&device,&context)` принимает объекты `windows` 0.62. Используйте контекст без динамических экземпляров классов шейдера. Сначала рисуйте фон приложения.
- [Live](src/live.rs) обслуживает документ в отдельном потоке. `update` принимает замыкание и возвращает `false`, если очередь заполнена. `try_frame` даёт короткий доступ к последнему кадру. Освобождайте `Live` и `Surface` до завершения основного потока.
- [Звук](src/sound.rs): `Player::play` принимает `Order` с путём к вашему файлу, уровнем в процентах и флагом `audition`. Декодирование — WAV или Media Foundation. Звуки в поставку не входят.

## Проверки

```powershell
cargo test --locked --all-targets
cargo run --locked --example window -- --smoke
cargo doc --no-deps --open
```

`--smoke` создаёт скрытое окно, вводит символ, активирует кнопку, проверяет текст и отрисовку, закрывает окно. В тестах есть проверки D3D11, ввода, звука, обновления кадра и фонового потока.

## Зависимости и права

В `vendor/` включены исходники [Blitz](https://github.com/DioxusLabs/blitz/tree/f3e1f422d83778d62e88aeb1641abe571bd9a7dd) 0.3.0-beta.8: `blitz-dom` и `blitz-paint` с локальными изменениями, а также `blitz-html`. Локальные зависимости подключены через `path`, секция `[patch]` в проекте пользователя не нужна. Изменения касаются CSS-селекторов, трансформаций, фокуса, SVG, обрезки, теней, анимаций и порядка отрисовки.

Лицензии Blitz: [MIT](vendor/LICENSE-MIT) или [Apache-2.0](vendor/LICENSE-APACHE). Для файлов с собственными уведомлениями, включая `vendor/blitz-dom/assets/default.css` (MPL-2.0), действуют указанные в них условия. Остальные внешние зависимости перечислены в `Cargo.lock`. Для собственного кода проекта публичная лицензия не назначена.

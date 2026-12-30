# cycles-ui

Библиотека для Windows x64. Разметку и стили задаёт приложение, события обрабатывает Rust. HTML разбирает Blitz, CSS — Stylo, раскладку считает Taffy. Vello CPU рисует кадр, DirectWrite работает со шрифтами. Результат можно прочитать как RGBA или вывести в Direct3D 11.

## Запуск примера

Нужны Rust stable с `x86_64-pc-windows-msvc` (от 1.96), Visual Studio Build Tools с C++ и Windows SDK, Python 3 для сборки Stylo. Проверено с Rust 1.100 и Python 3.12. При первом запуске Cargo скачает зависимости из crates.io. `build.rs` компилирует шейдеры через `d3dcompiler_47.dll` и встраивает их в библиотеку.

```powershell
gh repo clone kvatrix/cycles-ui
cd cycles-ui
# Если python.exe отсутствует в PATH:
# $env:PYTHON3 = (py -3 -c "import sys; print(sys.executable)")
cargo run --locked --example window
```

Введите имя и нажмите **Say hello**. Разметка со стилями — [window.html](examples/window.html), окно Win32 и обработчик кнопки — [window.rs](examples/window.rs). В примере для вывода используется GDI. После изменения HTML перезапустите `cargo run`: файл встроен через `include_str!`.

## Подключение

```toml
[dependencies]
cycles-ui = { git = "https://github.com/kvatrix/cycles-ui.git", tag = "v0.2.0" }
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

## Переход с 0.1 на 0.2

`Surface::new`, `resize`, `draw` и `pixels()` сохранили свои сигнатуры. В `Shown` буфер `pixels` теперь имеет тип `Arc<Vec<u8>>`. Ссылку на готовый кадр можно сохранить после выхода из `Live::try_frame`. Для чтения байтов используйте `frame.pixels.as_slice()`. Если формируете `Shown` вручную, передавайте `pixels: rgba.into()` и `..Default::default()`.

```rust
use cycles_ui::{Shown, Surface};
use std::sync::Arc;

let mut ui = Surface::embedded("<div>Hi</div>", 960, 540, 1.5);
let mut frame = Shown::default();
ui.present(&mut frame);
let snapshot = Arc::clone(&frame.pixels);
assert_eq!(snapshot.len(), 960 * 540 * 4);
```

`Shown::ink` ограничивает отрисовку видимой частью кадра. `None` означает всю поверхность. `dirty` содержит изменённые прямоугольники с последнего чтения, включая старое положение перемещённых элементов. При самостоятельном копировании очищайте `dirty` после успешной передачи. `Renderer::upload` делает это сам.

## Интерфейс приложения

- `Surface::new(html, width, height)` создаёт документ с масштабом 1. Используйте доверенную разметку, встроенные стили и `data:` для картинок. Движок не выполняет JavaScript и не загружает страницы по HTTP. Поддержка CSS зависит от Blitz и Taffy.
- Для HiDPI используйте `Surface::embedded(html, width, height, scale)` или `Live::new_scaled`. Размеры буфера задаются в физических пикселях. Масштаб равен DPI окна, делённому на 96. `resize` сохраняет масштаб, `resize_scaled` меняет его вместе с размером.
- `dom()` открывает [операции с DOM](src/dom.rs): `q`, `q_in`, `qa`, `set_text`, `set_html`, `set_style`, `toggle_class`, `input_value`, `set_select_index`, `set_range_value`. После замены разметки заново находите элементы по селектору. Пользовательский текст передавайте в `set_text`. Для `<canvas>` есть `set_picture` и `clear_picture`.
- Передавайте `pointer_move`, `pointer_down`, `pointer_up` и `wheel` в CSS-пикселях. Физические координаты указателя делите на `ui.scale()`. `center_of` уже возвращает CSS-пиксели. Кнопки и элементы с `data-action` возвращают `NodeId` при активации. Читайте `ui.dom().attr(id,"data-action")`. `wheel(x,y,notches)` прокручивает контейнеры `overflow:auto/scroll`, положительное значение — вверх.
- `key(&KeyEvent, down)` принимает DOM-имена клавиш и модификаторы. `Tab` и `Shift+Tab` меняют фокус, стрелки управляют `range` и `select`. Всплывающий список и сложные составные виджеты реализует приложение. Для вставки из Windows вызовите `ui.clipboard.use_system()`; по умолчанию буфер локальный. При потере фокуса вызывайте `blur()`.
- `advance(start.elapsed())` принимает время от создания документа. Вызывайте после событий, изменений DOM и `resize`, а также пока `is_animating()` истинно. `draw()` обновляет кеш. `pixels()` даёт premultiplied RGBA; `paint()` — отдельный буфер с прямой альфой и описания областей размытия фона.
- Для D3D11 храните `Shown::default()` между кадрами, вызывайте `ui.present(&mut shown)`, `renderer.upload(&mut shown)?`, `renderer.draw(&target, &shown.backdrops, (0,0))?`. `present` сам вызывает `draw`. `Renderer::new(&device,&context)` принимает объекты `windows` 0.62. При смене устройства используйте `Renderer::for_context`. Используйте контекст без динамических экземпляров классов шейдера. Сначала рисуйте фон приложения.
- `Renderer::draw_world` рисует список треугольников в координатах экрана. Вершина `WorldVertex` задаёт позицию в физических пикселях от левого верхнего угла и цвет `u32::from_le_bytes([r,g,b,a])` с прямой альфой.
- [Live](src/live.rs) обслуживает документ в отдельном потоке. `update` принимает замыкание и возвращает `false`, если очередь заполнена. `try_frame` даёт короткий доступ к последнему кадру. Освобождайте `Live` и `Surface` до завершения основного потока.
- [Звук](src/sound.rs): `Player::play` принимает `Order` с путём к вашему файлу, уровнем в процентах и флагом `audition`. Декодирование — WAV или Media Foundation. Звуки в поставку не входят.

## Проверки

```powershell
cargo test --locked --all-targets
cargo run --locked --example window -- --smoke
# Отдельно: аппаратный адаптер D3D11 и замеры производительности.
cargo test --locked --release --lib -- --ignored --test-threads=1 --nocapture
cargo doc --no-deps --open
```

`--smoke` создаёт скрытое окно, вводит символ, активирует кнопку, проверяет текст и отрисовку, закрывает окно. В тестах есть проверки D3D11, ввода, звука, обновления кадра и фонового потока.

## Зависимости и права

В `vendor/` включены исходники [Blitz](https://github.com/DioxusLabs/blitz/tree/f3e1f422d83778d62e88aeb1641abe571bd9a7dd) 0.3.0-beta.8: `blitz-dom` и `blitz-paint` с локальными изменениями, а также `blitz-html`. Локальные зависимости подключены через `path`, секция `[patch]` в проекте пользователя не нужна. Изменения касаются CSS-селекторов, трансформаций, фокуса, SVG, обрезки, теней, анимаций и порядка отрисовки.

Лицензии Blitz: [MIT](vendor/LICENSE-MIT) или [Apache-2.0](vendor/LICENSE-APACHE). Для файлов с собственными уведомлениями, включая `vendor/blitz-dom/assets/default.css` (MPL-2.0), действуют указанные в них условия. Остальные внешние зависимости перечислены в `Cargo.lock`. Для собственного кода проекта публичная лицензия не назначена.

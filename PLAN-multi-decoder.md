# Plan: Nhiều proto / decoding / auto-decode, gắn theo từng socket

## Vấn đề

Một trang có thể mở nhiều WebSocket, mỗi socket dùng proto và cách decode riêng. Hiện tại toàn bộ tool dùng **một** bộ decode chung:

| Chỗ | Hiện trạng | Hệ quả |
|---|---|---|
| `crates/proto/src/session.rs` `ProtoSession` | 1 `SchemaSet` (1 descriptor pool), 1 `Settings` (prefix, rules_enabled), 1 danh sách `AutoRule` | Hai proto cùng tên message sẽ đè nhau; `schema.rs` compile mọi file vào một pool |
| `opcode.rs` `read_registry` | Registry opcode toàn cục, "opcode khai báo đầu tiên thắng" | Socket A và B cùng dùng opcode 1002 cho hai message khác nhau thì B decode sai |
| `session.rs` `validate_rules` | Cặp (field, value) phải duy nhất toàn cục | Không thể có rule `field 1 = 1002` cho hai socket khác nhau |
| `Config` / `proto.json` | Một `schema_paths`, một `settings`, một `rules` | Không lưu được nhiều bộ |
| `gui/src/proto_ui.rs` | `ProtoUi.session` duy nhất; `row_text` và `proto_detail` gọi `session.decode(bytes, dir)` không biết frame thuộc socket nào | Mọi socket decode bằng cùng một bộ |
| Text frame | Chỉ pretty-print JSON (`detail_text`) | Không có "decoding" nào khác ngoài protobuf cho binary |

Điểm thuận lợi: `ProtoSession` đã tự chứa đủ (schema + settings + rules + `generation`), nên nó chính là một **decoder profile**. Việc chính là có nhiều profile và gắn socket vào profile, không phải viết lại phần decode.

## Mô hình mới

```
DecoderRegistry
 |- profiles: Vec<Profile>
 |    Profile { id, name, session: ProtoSession, codec, in_auto }
 |      session  = schema riêng + prefix riêng + rules riêng (mỗi profile 1 descriptor pool)
 |      codec    = Protobuf (mặc định) | Json | Text   (mở rộng sau, xem Giai đoạn 4)
 |      in_auto  = có tham gia dò tự động cho socket chưa gắn không
 `- bindings: Vec<Binding>            (thứ tự = độ ưu tiên, khớp đầu tiên thắng)
      Binding { match: UrlContains(s) | Subprotocol(s), direction: Option<Direction>, profile }
```

Mỗi socket được resolve ra một profile theo thứ tự:

1. **Chọn tay** cho socket đó (dropdown trong pane chi tiết, không lưu, mất khi đóng tool).
2. **Binding** đầu tiên khớp (URL chứa chuỗi, hoặc `Sec-WebSocket-Protocol`, tùy chọn theo hướng).
3. **Auto**: dò trong các profile `in_auto` (quy tắc bên dưới).
4. Không có gì: giữ hành vi hiện tại (text hiển thị như cũ, binary hiện Wire/Hex).

Chọn URL/subprotocol làm khóa vì `Connection` đã có `url` và `request_headers`, và message rules hiện có cũng khớp bằng `url_contains`, nên người dùng đã quen.

### Auto-decode giữa nhiều profile

Nguyên tắc hiện có là "không đoán" (`session.rs: Nothing is guessed`). Giữ nguyên:

- Với socket chưa gắn, thử decode frame bằng từng profile `in_auto`, **chỉ** bằng rule hoặc opcode khai báo trong schema của profile đó, không bằng suy diễn từ wire.
- Đúng **một** profile decode thành công: dùng nó, ghi nhớ cho socket đó (sticky, để không nhấp nháy giữa các frame), hiển thị "auto → TênProfile".
- Nhiều profile cùng thành công: **không chọn**, hiển thị "mơ hồ: A, B" kèm nút gắn nhanh. Không tự đoán.
- Không profile nào khớp: rơi xuống Raw/Wire như hiện nay.
- Sticky bị xóa khi registry đổi (thêm/sửa profile, binding, schema, rule).

### Lưu trữ

`proto.json` lên version 2:

```json
{ "version": 2,
  "profiles": [ { "id": 1, "name": "Lobby", "schemaPaths": [], "settings": {}, "rules": [], "inAuto": true } ],
  "bindings": [ { "match": { "urlContains": "lobby" }, "direction": null, "profile": 1 } ] }
```

File cũ (có `schemaPaths`/`settings`/`rules` ở gốc, không có `profiles`) được nâng cấp thành một profile "Default" có `inAuto: true` và không có binding, nên hành vi cũ giữ nguyên. Ghi vẫn bằng write-then-rename như `save_config`. Định dạng export/import rules giữ nguyên (`proto-inspector-rules`) và áp cho profile đang chọn.

## Thay đổi theo crate

**`proto`**
- Thêm `registry.rs`: `Profile`, `Binding`, `DecoderRegistry` với `resolve(conn: &ConnInfo) -> Resolution` (`Bound(id) | Auto(id) | Ambiguous(Vec<id>) | None`) và `decode(profile, frame, dir) -> Outcome`. `ConnInfo { url, subprotocol }` là kiểu nhỏ của `proto`, để `proto` vẫn không phụ thuộc `core`.
- `generation()` của registry = số tăng khi bất kỳ profile/binding nào đổi (thay cho `ProtoSession::generation` ở chỗ cache).
- `Config` thành `ConfigV2` + hàm migrate từ bản cũ. `annotate_export` nhận registry và tra profile theo URL của connection (xác nhận `Store::export` có url của connection cho từng entry; nếu chưa thì thêm).
- `ProtoSession`, `SchemaSet`, `opcode` giữ nguyên: mỗi profile có pool riêng nên hết đụng tên và đụng opcode.

**`gui`**
- `ProtoUi` giữ `registry` thay vì một `session`; `row_text(key, entry)` lấy `entry.conn` → URL/subprotocol → resolve (cache theo `conn id` + generation) → decode. Cache hàng giữ khóa `FrameKey`, vô hiệu khi generation đổi.
- Tab "Protobuf" đổi thành "Decoders": cột trái là danh sách profile (thêm, đổi tên, nhân đôi, xóa, bật/tắt auto); cột phải là ba section sẵn có (Schemas, Decoding, Auto-decode rules) áp cho profile đang chọn; bên dưới là bảng Bindings (thứ tự, sửa, xóa) và cột "đang khớp socket nào".
- Danh sách socket bên trái hiển thị nhãn profile ("→ Lobby", "auto → Game", "mơ hồ").
- Pane chi tiết: dropdown "Decode with: Auto / từng profile / Không" cho socket của frame đang chọn, và nút "Gắn URL này vào profile…" (cùng kiểu với "Make rule for messages like this", sinh binding từ URL).
- `proto_detail`, `row_text`, `protobuf_tab` bỏ giả định "một session".

**`gui/main.rs`**
- `--proto <path>` giữ nguyên, nạp vào profile "Default". Thêm `--proto NAME=PATH` (lặp được) để tạo profile có tên khi chạy từ dòng lệnh; bỏ qua `--bind` ở giai đoạn đầu.

**`core`, `browser`, `netsim`**: không đổi.

## Các bước thực hiện

Mỗi bước phải qua phần kiểm tra trước khi sang bước sau.

| # | Việc | Kiểm tra |
|---|---|---|
| 1 | `DecoderRegistry` + `Profile` trong `proto`, chưa đụng GUI. Migrate config cũ → 1 profile Default | Test: file `proto.json` cũ nạp ra 1 profile, decode cho kết quả y hệt trước. Test cũ trong `crates/proto/tests/decode.rs` vẫn qua nguyên vẹn |
| 2 | Binding + `resolve` (URL, subprotocol, hướng, thứ tự) | Test: hai binding chồng nhau thì cái trên thắng; socket không khớp trả `None` |
| 3 | Cô lập: hai profile cùng opcode 1002, hai message khác nhau, cùng rule `field 1 = 1002` | Test: socket A decode ra type A, socket B ra type B; trước thay đổi test này phải **fail** (chứng minh bug có thật) |
| 4 | Auto: một khớp, nhiều khớp, không khớp, sticky, xóa sticky khi registry đổi | Test từng nhánh; nhiều khớp phải trả `Ambiguous`, không tự chọn |
| 5 | GUI: `ProtoUi` dùng registry, `row_text`/`proto_detail` tra theo socket; chưa làm UI chỉnh profile (tạm 1 profile) | `crates/gui/tests/ui.rs` hiện có vẫn qua; hai socket giả lập trong test hiển thị hai nhãn type khác nhau |
| 6 | GUI: tab Decoders, bảng Bindings, dropdown theo socket, nhãn trên danh sách socket, nút gắn nhanh | Làm lại kịch bản "hai socket, hai proto" chỉ bằng UI. Lưu, đóng, mở lại: profile và binding còn nguyên |
| 7 | Export JSON dùng đúng profile theo socket, `--proto NAME=PATH` | Export từ phiên có hai socket: mỗi frame có `protobuf.type` đúng profile của nó |
| 8 | Test E2E với Chrome thật: mở rộng `tools/test-page` (tham số để mở 2 socket, mỗi socket gửi binary theo một proto khác nhau; echo-server trả lại) | `tests/e2e`: hai socket cùng trang, mỗi cái decode đúng. Chạy `cargo test --workspace -- --test-threads=1` |
| 9 | Dọn: cập nhật README (mục Protobuf), dừng mọi process test (echo-server, Chrome) và kiểm tra port đã nhả | Không còn process/port do test mở |

## Giai đoạn 4 (làm sau, chỉ khi cần): thêm loại decoding

Khung `codec` ở trên chừa chỗ cho: JSON/text có định dạng riêng, MessagePack, nén (gzip/zlib/deflate) bọc ngoài, text frame chứa base64 của protobuf. Mỗi loại là một codec nhỏ nhận `&[u8]` trả `Outcome`, thêm vào profile mà không đổi mô hình binding. Không làm ở lần đầu vì chưa biết trang thực tế dùng loại nào.

## Rủi ro và giới hạn

- **Cùng URL, khác trang**: hai trang mở cùng URL socket mà dùng proto khác nhau thì binding theo URL không phân biệt được. `Connection` hiện không giữ URL trang gốc. Cách xử lý (nếu cần) là thêm origin trang vào `Event::Created` từ lớp CDP, tách thành việc riêng.
- **Auto mơ hồ** là kết quả đúng, không phải lỗi: chọn sai âm thầm còn tệ hơn không chọn.
- **Bộ nhớ và thời gian compile**: mỗi profile giữ một descriptor pool riêng. Chấp nhận được với vài chục profile; compile chạy khi nạp/reload, không chạy theo frame.
- **Dò auto tốn CPU** với log lớn: chỉ áp cho socket chưa gắn, kết quả cache theo `FrameKey` và sticky theo socket.
- **Tương thích**: file `proto.json` cũ phải mở được; file version 2 ghi ra sẽ không mở được bằng bản tool cũ (chấp nhận, ghi rõ trong README).
- Log vẫn chỉ ở bộ nhớ; không lưu payload vào `proto.json`.

## Giả định cần bạn xác nhận

1. "Decoding" trong yêu cầu = prefix + loại mã hóa (protobuf, và sau này JSON/msgpack/nén). Plan làm protobuf trước, chừa chỗ cho các loại còn lại.
2. Khóa gắn socket = URL chứa chuỗi hoặc subprotocol là đủ. Nếu thực tế cần phân biệt theo trang hoặc theo header khác, thêm một loại `match`.

# X-Bot bằng Rust

Bản chuyển từ source Python/Django trong `bot-telegram-main.zip` sang Rust: Telegram long polling, quản lý nhiều bot, PostgreSQL, Microsoft Graph, Outlook REST fallback, IMAP OAuth, trang quản trị và trang xem thư. Không cần Python khi chạy.

## Vấn đề đã sửa

- Chọn một tài khoản bằng nút bấm chỉ đọc **một dòng** theo `(user_id, id)`, không tải mọi refresh token của user.
- Menu phân trang 15 tài khoản; truy vấn danh sách chỉ lấy ID, email, ghi chú và tenant. `/listmail` giữ email đầy đủ/tenant; tin dài tự chia với bàn phím ở phần cuối.
- `/them` kiểm tra truy cập hộp thư trước khi lưu, chạy nền và ghi dần từng dòng xác minh thành công. Dòng email/combo trùng vẫn tạo tài khoản riêng như v1; trong cùng lô, credentials giống nhau dùng chung một lượt kiểm tra. Thao tác cập nhật theo email trong quản trị là chức năng riêng.
- `/readall` chạy nền: tối đa hai công việc, mỗi công việc chuẩn bị hai lượt đọc và giữ thứ tự kết quả. `/readall` và kiểm tra nhập tài khoản dùng chung tối đa hai lượt I/O nền toàn tiến trình để chừa slot đọc tương tác. `/cancel` dừng công việc, giữ kết quả đã lưu và xử lý token đã xoay vòng.
- HTTP bất đồng bộ, dùng lại kết nối; token được cache; cùng tài khoản có khóa riêng để tránh đổi token đồng loạt. Lỗi một mail không khóa toàn bộ mail khác.
- Có timeout cả HTTP/IMAP và toàn thao tác; giới hạn response/cache/hàng đợi. IMAP lấy cửa sổ thư cần đọc bằng một `FETCH`, không `SEARCH ALL` và tải từng thư tuần tự.
- Tái sử dụng phiên IMAP đã xác thực, tối đa 32 phiên nhàn rỗi trong 90 giây. Mỗi lần đọc vẫn `EXAMINE`/`FETCH` thư hiện tại; không dùng cache kết quả hộp thư.
- Đọc mail bắt đầu đồng thời với phản hồi Telegram. Chỉ hiện “Đang đọc…” sau 300 ms nếu cần, rồi sửa chính tin đó thành kết quả; không nối thêm lượt mạng Telegram trước khi bắt đầu đọc.
- Refresh token mới được lưu bằng compare-and-swap, tránh ghi đè token vừa nhập lại. Log không ghi token, password hoặc nội dung thư.
- Giữ cơ chế đổi token không gửi `scope` trước như Python để dùng quyền đã được cấp. Chọn giao thức theo quyền token; fallback Outlook REST/IMAP có giới hạn, giữ token kế thừa khi yêu cầu thêm scope bị từ chối.
- Khôi phục luồng menu, mã có thể sao chép kèm ngữ cảnh, ghi chú và xuất tài khoản đúng chat/nhóm như v1. Mail HTML ưu tiên phần HTML của MIME, giữ CSS/ảnh đã lọc, nút Copy và chế độ mở rộng Telegram WebApp.

Xem [phân tích source gốc](docs/PHAN_TICH.md), [lệnh Telegram](docs/TELEGRAM.md), [đối chiếu v1](docs/PARITY_V1.md) và [kết quả kiểm thử](docs/KIEM_THU.md).

Một phép đo nhỏ trên **cùng một tài khoản thật**, so sánh backend Rust trước và sau tối ưu tái sử dụng phiên IMAP:

| Thao tác | Trước | Sau |
| --- | ---: | ---: |
| Đọc đầu tiên khi chưa có phiên | 1.781 ms | 1.790 ms |
| Đọc lại, trung bình mẫu đo | 1.339 ms | 501,5 ms |
| Xem chi tiết | 1.256 ms | 457 ms |
| Lấy mã | 1.316 ms | 535 ms |

Thời gian đọc lại giảm khoảng **62,5%** trong mẫu này; lượt đầu chưa cải thiện. Đây là mẫu nhỏ, đo backend, không gồm Telegram đầu cuối và không phải benchmark Python/Rust hay tải production. Không suy ra cùng tỷ lệ cho mọi tài khoản hoặc mạng.

## Chạy mới bằng Docker

```sh
cp .env.example .env
openssl rand -hex 32
openssl rand -hex 32
```

Điền hai chuỗi riêng vào `ADMIN_PASSWORD`, `SIGNING_SECRET`; đặt `DB_PASSWORD` mạnh. `ADMIN_PASSWORD` cần ít nhất 8 ký tự, hỗ trợ ký tự như `@`; `SIGNING_SECRET` cần ít nhất 32 ký tự. Bản mẫu cố ý không khởi động với giá trị mặc định. Có thể để `BOT_TOKEN` trống và thêm bot trong trang quản trị.

```sh
docker compose up -d --build
docker compose logs -f bot
```

Mở `http://127.0.0.1:8086/admin` trên máy chủ, hoặc đi qua reverse proxy HTTPS. Đăng nhập bằng `ADMIN_PASSWORD`. Dùng SSH tunnel nếu thao tác từ máy khác. Cổng database không public. Container ứng dụng chạy bằng user không phải root.

Đặt `PUBLIC_BASE_URL=https://ten-mien-cua-ban.com` để bot có nút xem thư trên web. Giá trị không rỗng trong database/trang quản trị được ưu tiên; `.env` là dự phòng khi database chưa đặt URL. Bot cần quyền BotFather tương ứng để đọc lệnh trong group; bot cần quyền xoá tin nếu muốn xoá lệnh có thông tin đăng nhập. Không có quyền xoá thì Telegram có thể giữ tin gốc.

Trang quản trị có tổng quan với số liệu database thật, Bots, Người dùng, Tài khoản mail, Tính năng, Phân quyền và Cấu hình. Các trang hỗ trợ tìm kiếm/lọc/phân trang, tạo/sửa/xoá bản ghi và thao tác hàng loạt phù hợp; có kiểm tra bot bằng `getMe`, liên kết tính năng từng bot, ma trận quyền người dùng và cấu hình có giá trị bí mật được che. Tài khoản mail có thao tác thêm mới, sửa theo ID và cập nhật theo email riêng biệt. Các thay đổi vẫn kiểm tra đăng nhập và CSRF.

Tài khoản đăng nhập Django không được sử dụng: đây là trang quản trị Rust với một mật khẩu quản trị cấu hình trên máy chủ. `/admin/login` và `/admin/login/` đều hoạt động; lỗi đăng nhập giữ lại form trống để thử lại, có nút hiện/ẩn mật khẩu. Giao diện hỗ trợ màn hình di động.

Khi đổi `ADMIN_PASSWORD` trong `.env` bằng Docker Compose, tạo lại riêng container bot để áp dụng: `docker compose up -d --no-deps --force-recreate bot`. Chỉ `docker restart` không nạp lại biến môi trường từ file. Đổi mật khẩu sẽ vô hiệu hóa phiên đăng nhập cũ.

## Chuyển dữ liệu từ bản Python

**Không xoá mail để chuyển.** Schema dùng đúng bảng và ID cũ (`bots`, `telegram_users`, `mail_accounts`, `features`, `bot_features`, `user_permissions`, `bot_settings`). Migration chỉ tạo bảng/cột/index còn thiếu; không xoá dữ liệu, không tự gộp các dòng trùng đã tồn tại.

Nên thử trên database khôi phục từ backup trước. Chạy từng lệnh dưới đây trong đúng thư mục của từng bản; không chạy script triển khai cũ vào thư mục Rust.

1. Trong thư mục Python cũ, dừng **bot** để không có hai tiến trình dùng cùng Telegram token. Giữ database chạy. Tạo backup:

```sh
docker compose -f docker-compose.prod.yml stop bot
docker compose -f docker-compose.prod.yml exec -T db sh -c 'pg_dump -U "$POSTGRES_USER" -d "$POSTGRES_DB" -Fc' > readmail-backup.dump
```

2. Chép backup vào thư mục Rust. Điền `.env` của Rust. Lần chuyển database mới, để `BOT_TOKEN` trống; các bot đã có trong backup sẽ tự chạy. Khởi động database mới và khôi phục khi database còn trống:

```sh
docker compose up -d --wait --wait-timeout 60 db
docker compose exec -T db sh -c 'pg_restore --no-owner --no-privileges --exit-on-error -U "$POSTGRES_USER" -d "$POSTGRES_DB"' < readmail-backup.dump
docker compose up -d --build bot
docker compose logs -f bot
```

Compose Rust có tên project và volume riêng, không tự ghi vào volume của bản Python. Nếu `pg_restore` lỗi, dừng và kiểm tra database đích; không lặp khôi phục vào database đã có dữ liệu.

3. Mở quản trị kiểm tra số tài khoản/user/quyền, `/menu`, `/mail`, `/code`, `/them` và `/readall` trên một tài khoản thử trước. Đổi reverse proxy sang cổng Rust. Nếu cần quay lui: dừng bot Rust trước, sau đó khởi động lại bot Python với database cũ. Dữ liệu mới phát sinh ở Rust sau khi chuyển không tự đồng bộ về database cũ; giữ backup mới trước khi quay lui.

Các link xem thư và nút Telegram cũ được ký/định dạng bằng Python sẽ không dùng tiếp được; gửi `/menu` để tạo nút và link mới. Tài khoản/ghi chú/quyền trong database vẫn giữ nguyên. Refresh token/credentials là dữ liệu nhạy cảm: hạn chế quyền truy cập backup, `.env` và database như bản cũ.

**Nhập trùng giữ hành vi v1:** `/them` thêm dòng mới, không tự thay credentials các tài khoản đã có. ID, ghi chú và các dòng trùng cũ giữ nguyên. Nếu chủ động dùng thao tác cập nhật theo email trong quản trị, email được so sánh không phân biệt hoa/thường trong cùng user; credentials của các dòng khớp được cập nhật, giữ ID/ghi chú. Muốn sửa riêng một dòng, dùng form sửa theo ID.

## Kiểm tra tài khoản trước khi thêm

`/them`, `/addmail`, nội dung gửi tiếp và file TXT đều được kiểm tra bằng cách đổi token rồi truy cập hộp thư. Chỉ xác minh cú pháp hoặc đổi token thành công chưa đủ để lưu. Hộp thư rỗng vẫn được chấp nhận nếu truy cập được. Khi nhà cung cấp xoay refresh token, database lưu token mới; dòng gốc dùng cho Xuất TK vẫn được giữ.

Chuẩn hoá văn bản dùng chung cho Telegram và quản trị: chữ Unicode kiểu đậm/nghiêng toán học, ký tự fullwidth và ligature tương thích được chuyển bằng NFKC; ký tự điều khiển/vô hình đã biết được bỏ. Telegram vốn đã có bước NFKC, nay dùng cùng hàm với các đường nhập khác. Chữ hoa/thường và dấu `!`, `*`, `$` trong email/token được giữ; định dạng đậm/nghiêng của Telegram chỉ là metadata nên không bị dùng để cắt ký tự. Không tự bóc dấu Markdown được gõ nguyên văn. Có thể gửi file TXT với caption `/them` hoặc `/addmail` để bắt đầu kiểm tra ngay.

Một lô có cả tài khoản tốt và lỗi sẽ lưu dần các dòng tốt theo thứ tự, giữ dòng trùng hợp lệ. Bot báo số đang kiểm tra/đã lưu/bị từ chối, kèm số dòng gốc và lý do an toàn cho tối đa 30 lỗi đầu. Dòng trống không làm lệch số dòng; mật khẩu, token và nguyên văn dòng lỗi không được đưa vào thông báo. Lỗi mạng, hết thời gian hoặc giới hạn nhà cung cấp được báo để thử lại, không kết luận tài khoản hỏng vĩnh viễn.

File `.txt` hoặc MIME `text/*` được tải xong mới xoá; file sai loại/quá lớn/tải lỗi giữ lại và vẫn cho gửi lại trong phiên nhập. Tin combo được xoá khi có dấu `|` sau chuẩn hoá, còn văn bản không có dấu hiệu combo được giữ để sửa. Trạng thái tải/kiểm tra/kết quả dùng cùng tin nhắn. Trong nhóm, chỉ phản hồi thông tin `/start`, `/help`, `/id`, `/features` tự xoá sau 60 giây như v1; kết quả mail/nhập tài khoản không có TTL xoá chung.

Mỗi bot/chat/người dùng chỉ có một lượt nhập đang chạy; toàn tiến trình tối đa bốn lượt nhập. Công việc kiểm tra không giữ hàng đợi chat, nên `/menu` và đọc tài khoản đã có vẫn dùng được. `/cancel` ngừng các lượt chưa kiểm tra; kết quả đã xác minh xong được lưu, dòng chưa xác minh không được thêm. Quyền người dùng được kiểm tra lại trước mỗi lần ghi; lỗi database/thu hồi quyền làm dừng lô. Kết quả đã lưu không bị rollback khi dòng khác lỗi hoặc người dùng huỷ.

Quản trị cũng dùng cùng kiểm tra hộp thư khi thêm tài khoản hoặc đổi thông tin xác thực. Chỉnh metadata/ghi chú mà giữ credentials không phát sinh kiểm tra mạng. Kiểm tra truy cập hộp thư trước khi lưu là phần bổ sung theo yêu cầu mới; không phải hành vi của source v1.

## Cấu hình và giới hạn

| Mục | Giá trị / cách áp dụng |
|---|---|
| `MAX_MAIL_WORKERS` | 16 mặc định khi database mới; 4–100; đọc lại mỗi 30 giây |
| `TOKEN_EXCHANGE_CONCURRENCY` | 4 mặc định khi database mới; 1–50; đọc lại mỗi 30 giây |
| `BOT_CHECK_INTERVAL` | 10 giây; đọc lại ở mỗi chu kỳ, 3–3600 |
| `PUBLIC_BASE_URL` | Ưu tiên database, `.env` dự phòng; supervisor áp dụng URL thay đổi theo chu kỳ |
| `ADMIN_PASSWORD` | Ít nhất 8 ký tự; đổi biến môi trường rồi tạo lại container bot |
| HTTP / IMAP timeout | 12 giây mỗi request / phiên IMAP |
| Toàn thao tác mail | 40 giây, gồm thời gian chờ slot |
| Token cache | Tối đa 2.048 tài khoản, tự loại mục không hoạt động |
| Phiên IMAP nhàn rỗi | Tối đa 32; TTL 90 giây; vẫn đọc trạng thái/thư mới mỗi yêu cầu |
| Đọc tương tác / công việc nền | 16 việc tương tác mỗi bot; 2 job `/readall`, 4 job nhập; tổng I/O nền dùng chung tối đa 2 |
| `/them` | `.txt` tối đa 2 MiB, tối đa 10.000 dòng có nội dung; UTF-8/UTF-16; chỉ lưu dòng truy cập được hộp thư |
| Danh sách thư | Lệnh tối đa 50/lượt; nút 10/trang, tiếp tục đến hết thư, không còn chặn ở 1.000 vị trí |
| IMAP | INBOX; preview 128 KiB/thư, chi tiết tối đa 2 MiB |
| Graph | Các thư theo `/me/messages`; response tối đa 4 MiB |
| Link xem thư | Hết hạn sau 30 phút; kiểm tra lại user/quyền/tài khoản |

Lần đổi refresh token đầu tiên không gửi `scope` để kế thừa quyền đã cấp như source Python; bot ưu tiên giao thức phù hợp với token rồi chỉ thử fallback khi lỗi cho phép. Graph dùng quyền `Mail.Read`; IMAP OAuth dùng `IMAP.AccessAsUser.All` và cần IMAP được bật. Fallback Outlook REST được giữ để tương thích các token cũ. Nếu yêu cầu thêm scope bị từ chối, token kế thừa vẫn được giữ để thử giao thức phù hợp; lỗi grant gốc bị thu hồi hoặc throttling không tạo vòng thử vô ích. Bot không thể tự cấp thêm quyền OAuth trên Microsoft.

Password trong dòng combo được giữ để xuất nguyên bản; xác thực mail vẫn dùng refresh token như source cũ. Nút Xuất TK của chủ sở hữu trả dữ liệu vào đúng chat nơi bấm, kể cả nhóm, như v1.

HTML mail ưu tiên phần HTML khi MIME chứa cả plain text và HTML. Trình xem giữ CSS, cấu trúc bảng, ảnh HTTP(S)/data và liên kết hợp lệ trong iframe sandbox; chặn mã thực thi, form và URL nguy hiểm. Liên kết mở tab mới; có nút Copy và Telegram WebApp `ready`/`expand`. Một số nội dung bị lọc hoặc vượt giới hạn tải vẫn có thể hiển thị khác ứng dụng mail gốc.

Giới hạn worker/token cập nhật mỗi 30 giây, không cần restart. Khi giảm giới hạn, các lượt đang chạy được hoàn tất trước khi thu hồi đủ slot. Thay đổi danh sách bot, token bot, URL và trạng thái được supervisor cập nhật theo chu kỳ. Bật/tắt tính năng/quyền được kiểm tra từ database ở từng yêu cầu.

## Build và kiểm thử

Rust >= 1.88, PostgreSQL 16. HTTP và IMAP dùng rustls với WebPKI roots, không cần OpenSSL. Trên macOS dùng toolchain Rust và PostgreSQL cài sẵn.

```sh
cargo build --release --locked
cp .env.example .env
# Điền cấu hình trước khi chạy
./target/release/bot-telegram-rust
```

VPS ít RAM có thể dùng binary Linux tĩnh build trên máy khác, tránh chạy compiler trên VPS. Với `cargo-zigbuild`, Zig và target Rust tương ứng đã cài:

```sh
cargo zigbuild --release --locked --target x86_64-unknown-linux-musl
cp target/x86_64-unknown-linux-musl/release/bot-telegram-rust ./bot-telegram-rust
docker build -f Dockerfile.prebuilt -t readmail-bot:rust .
docker compose up -d --no-build
```

Image `scratch` này chỉ chứa binary, chạy UID 10001, không có shell. Kiến trúc binary phải trùng VPS. CA roots đã nhúng trong chương trình; không tắt xác minh TLS.

Compose mặc định dùng image `readmail-bot:rust`, khớp lệnh build trên; `--no-build` dùng image đã tạo. Nếu đặt `READMAIL_IMAGE` khác trong `.env`, dùng chính giá trị đó làm tag khi build. Các lệnh Compose mẫu dành cho stack mới trong repository này. Với VPS đã có stack production, tiếp tục dùng đúng project, file Compose, database và volume đang chạy; không khởi tạo thêm stack mặc định trong thư mục triển khai cũ.

Chỉ chạy migration: `cargo run --locked -- --migrate-only` (vẫn cần cấu hình hợp lệ). Không cần bot token để chạy kiểm thử:

```sh
cargo test --locked
cargo clippy --all-targets --locked -- -D warnings
# Dùng database test riêng, user có quyền CREATE SCHEMA:
TEST_DATABASE_URL=postgresql://user:password@127.0.0.1:5432/bot_test cargo test --test database --locked -- --ignored --test-threads=1 --nocapture
```

Test PostgreSQL được đánh dấu `ignored` để không vô tình dùng database thật. Mỗi test tạo schema riêng và chỉ xoá schema test. Các bài integration kiểm tra dữ liệu Django cũ, nhập thêm dòng trùng và cập nhật riêng, rollback/đồng thời, phân quyền, refresh token CAS, truy vấn 10.000 tài khoản, CRUD/quyền quản trị và đăng nhập bằng mật khẩu mẫu 9 ký tự có `@` — gồm cả khởi động binary thực tế.

Unit/mock tests kiểm tra token/cache/timeout, tái sử dụng và khôi phục phiên IMAP, thay đổi giới hạn lúc đang chạy, MIME HTML, trình xem thư, entities/callback Telegram, xuất đúng nhóm, bulk có thứ tự/giới hạn và lưu token khi huỷ. Kiểm thử nhập bao gồm lô tốt/lỗi lẫn nhau, số dòng gốc, lỗi an toàn, kiểm tra một lần cho credentials trùng, ghi từng dòng với token mới, hủy trước khi bắt đầu và giữ kết quả đã xác minh khi hủy. Mock Telegram kiểm tra đọc mail diễn ra đồng thời với tin trạng thái mà không gửi tin thật.

Các lần build macOS/Linux musl, kiểm thử database, kiểm tra giao diện, probe tài khoản thật và trạng thái triển khai được ghi tại [KIEM_THU.md](docs/KIEM_THU.md), cùng số lượng test của lần chạy cuối. Số đo database và backend thực tế không thay thế kiểm thử tải production hoặc phép so sánh với Python.

Tài liệu API tham chiếu: [Telegram Bot API](https://core.telegram.org/bots/api), [Microsoft Graph list messages](https://learn.microsoft.com/en-us/graph/api/user-list-messages), [Microsoft IMAP OAuth](https://learn.microsoft.com/en-us/exchange/client-developer/legacy-protocols/how-to-authenticate-an-imap-pop-smtp-application-by-using-oauth), [SQLx](https://docs.rs/sqlx/0.8.6/sqlx/), [Axum](https://docs.rs/axum/0.8.9/axum/).

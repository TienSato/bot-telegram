# Đối chiếu chức năng v1 Python → Rust

Đối chiếu ngày 01/12/2026 với source `bot-telegram-main.zip`, khớp [commit v1 `801c0310c9733ef59324f1610f70c11dc143b627`](https://github.com/TienSato/bot-telegram/tree/801c0310c9733ef59324f1610f70c11dc143b627). Liên kết cố định này vẫn truy lại được Python gốc khi nhánh chính chuyển sang Rust. Đây là kiểm tra hành vi của mã nguồn và các bài kiểm thử tương ứng, không phải cam kết sao chép từng widget Django hay mọi câu chữ. Giao diện quản trị mới và cách đăng nhập bằng mật khẩu cấu hình là thay đổi đã được yêu cầu; luồng đọc thư và thao tác của người dùng được đối chiếu riêng.

Các đường dẫn ở cột v1 thuộc source Python gốc. Các đường dẫn Rust thuộc repository này. Trạng thái “đã có” nghĩa là có triển khai tương ứng trong source; bằng chứng kiểm thử và giới hạn được ghi cuối tài liệu.

## Dữ liệu, quyền và vòng đời bot

| Chức năng v1 / bằng chứng | Bản Rust hiện tại | Trạng thái |
|---|---|---|
| Bảy bảng ứng dụng, ID bigint, FK và dữ liệu cũ — `core/models.py` | `migrations/0001_compatible_schema.sql`, `src/db.rs::migrate` bổ sung schema/index, giữ ID và dòng trùng | Đã kiểm tra trên schema kiểu Django không có SQL default |
| Mail thuộc người dùng, dùng được qua các bot — `core/db.py::get_user_accounts` | Mọi lookup thao tác người dùng theo `user_id` cùng `id`; menu chỉ lấy `id/email/note/tenant_id` | Đã có; kiểm tra cách ly hai người dùng |
| `/them` luôn thêm dòng, kể cả email trùng — `handlers.py::_import_credentials_text`, `core/db.py::add_mail_account` | `Db::append_accounts` giữ thứ tự/casing/raw input/dòng cũ; luồng nhập mới chỉ thêm từng dòng sau khi kiểm tra hộp thư thành công | Giữ bản ghi trùng; tài khoản lỗi không được thêm theo yêu cầu kiểm tra mới |
| Quyền mặc định cho phép; chặn user/tắt feature/quyền riêng — `core/db.py::get_user_permission` | `Db::allowed`; kiểm tra thêm feature của bot trong Telegram | Đã có; không dùng `is_admin` để vượt quyền mail |
| Tạo/cập nhật user khi nhận sự kiện — `bot/middlewares.py::AuthMiddleware` | `Db::ensure_user` cập nhật metadata, hạn chế ghi `last_active` liên tục | Đã có; thời gian hoạt động ghi tối đa khoảng một lần/phút khi metadata không đổi |
| Nhiều bot, đổi token/bật tắt tự áp dụng — `run.py::BotManager`, `bot/bot.py::setup_bot` | `main.rs::supervise`; dừng task cũ trước khi tạo poller mới, quản lý các job con | Đã có |
| Chu kỳ bot đọc từ admin — `run.py` | `BOT_CHECK_INTERVAL` được đọc lại ở supervisor; giữ lần hợp lệ trước khi giá trị mới sai/thiếu hoặc DB lỗi | Đã khôi phục cả fallback v1 |
| Tạo lại feature/setting mặc định còn thiếu mỗi lần khởi động — `run.py::init_db`, `core/db.py::init_default_features/init_default_settings` | `Db::ensure_defaults` chỉ chèn dòng thiếu, không reset value/description/secret/disabled hiện có; gọi sau nhánh `--migrate-only` | Đã khôi phục; regression PostgreSQL |
| Worker/token đọc lại khoảng 30 giây — `service.py::_get_executor` | `main.rs::refresh_mail_limits`, `MailService::reconfigure_limits`; giữ cache/session, không chặn vòng giám sát bot | Đã khôi phục; giảm giới hạn chờ lượt đang chạy hoàn tất |
| URL web ưu tiên database rồi `.env` — `handlers.py::_render_list_page` | `Db::effective_public_base_url`; supervisor và cookie đăng nhập cùng ưu tiên DB không rỗng | Đã khôi phục; có test ưu tiên/fallback |

Tác vụ **“Cập nhật thông tin theo email” trong admin** vẫn dùng upsert theo người dùng + email không phân biệt hoa/thường và được ghi rõ trên form. Nó cập nhật mọi dòng trùng, giữ ID/ghi chú. Nút **“Thêm tài khoản mới”** và `/them` đều thêm bản ghi mới; sửa riêng một dòng dùng **“Chỉnh sửa tài khoản”** theo ID. Không dùng upsert thay cho luồng nhập Telegram nữa. Thao tác thêm hoặc thay credential chỉ ghi database sau khi kiểm tra quyền truy cập hộp thư thành công.

## Kiểm kê độc lập các hàm nền và vòng đời

Đợt rà soát cuối đọc trực tiếp các hàm Python và đường gọi Rust, không suy ra đủ chức năng chỉ từ tên bảng hoặc tài liệu. `core/db.py` có 19 helper ứng dụng, được đối chiếu theo nhóm sau:

| Helper v1 | Đường thực thi Rust |
|---|---|
| `get_active_bots`, `get_bot_feature_names` | `Db::active_bots`, `main::supervise` và cờ readmail theo từng bot |
| `get_or_create_user`, `update_last_active` | `Db::ensure_user`; giữ metadata, giảm tần suất ghi last_active |
| `get_user_accounts`, `add_mail_account`, `set_account_note`, `remove_mail_account`, `remove_all_mail_accounts` | Truy vấn page/một account theo owner, `append_accounts`, `set_note`, hai API xoá; admin sửa riêng ID hoặc upsert riêng |
| `get_all_features`, `set_feature_enabled` | `/features` truy vấn database; admin feature CRUD/bulk và trạng thái global |
| `get_user_permission`, `set_user_permission`, `get_user_permissions` | `Db::allowed`, admin permission CRUD và ma trận; thiếu dòng quyền mặc định cho phép |
| `get_setting`, `get_all_settings`, `set_setting` | `Db::setting`, admin setting CRUD và các vòng đọc lại cấu hình |
| `init_default_settings`, `init_default_features` | `Db::ensure_defaults` khi chạy ứng dụng; migration-only chỉ chạy migration |

`core/models.py` có bảy model ứng dụng; `core/admin.py` có sáu nhóm quản trị cùng inline BotFeature/MailAccount/UserPermission. Các action ban/unban, cấp/bỏ admin, cấp/từ chối mọi feature, bật/tắt bot/feature, kiểm tra bot và đổi quyền đã đối chiếu với từng nhánh `admin_management::perform`/`bulk_action`. Quan hệ inline được thao tác qua form/liên kết/ma trận của giao diện mới.

`run.py::BotManager` được đối chiếu ở các nhánh thêm bot, tắt/xoá bot, đổi token/feature, poller kết thúc và chu kỳ đọc lại. `web/views.py` được đối chiếu ở setup, link mail, mã HTTP và xử lý liên kết ngoài. Các thiếu sót tìm thấy trong vòng rà cuối đã bổ sung: khởi tạo lại default còn thiếu, giữ chu kỳ hợp lệ trước, tenant trong menu tài khoản, timestamp admin chỉ đọc, kết quả getMe có danh tính từng bot, và HTTP 404/403 cho account đã xoá/quyền bị thu hồi.

## Luồng Telegram

| Luồng v1 / bằng chứng | Bản Rust hiện tại | Trạng thái |
|---|---|---|
| `/start`, `/help`, `/id`, thông tin cá nhân — `bot/common.py` | Chào theo tên, ID/username/tên hiển thị, danh sách lệnh; định dạng bằng Telegram entities | Đã khôi phục |
| Phản hồi thông tin trong nhóm tự xoá 60 giây — `bot/common.py::_reply_info` | `Runtime::info`, task xoá có giới hạn vòng đời | Đã khôi phục; phụ thuộc quyền xoá tin của bot |
| `/features` — `bot/common.py::cmd_features` | Liệt kê mọi feature trong database, global enable và quyền riêng mặc định cho phép; bổ sung trạng thái tắt readmail của bot | Đã khôi phục; test phân biệt từng trạng thái và danh sách rỗng |
| `/them`, `/addmail`, nhập nhiều dòng/TXT — `handlers.py:cmd_addmail`, `process_addmail_document` | FSM nhập, UTF-8/BOM/UTF-16/Latin-1, NFKC, bỏ ký tự vô hình, tenant alias/GUID, raw input để xuất lại | Đã có; không lặp dòng lỗi chứa credential vào phản hồi |
| `/menu`, `/listmail`, ghi chú trên nút tài khoản — `kb_accounts_list`, `cmd_menu` | Menu phân trang 15 tài khoản, hiển thị ghi chú; `/listmail` giữ email đầy đủ/tenant trên từng trang, chia tin dài với keyboard ở phần cuối; callback gắn chủ sở hữu | Đã có; phân trang là thay đổi có chủ ý |
| Menu tài khoản và nút quay lại sửa tin hiện tại — `cb_menu`, `cb_account_menu` | Sửa tin/menu tương ứng, giữ các nút đọc/code/xuất/ghi chú/xoá | Đã khôi phục |
| `/mail`, `/code`, `/codes` cần STT; mặc định 5 thư, tối đa 50 — `cmd_mail`, `cmd_code`, `cmd_codes` | Yêu cầu STT rõ ràng, truy vấn một dòng; giới hạn số thư tương ứng | Đã khôi phục; không tự chọn tài khoản 1 |
| Danh sách thư 10 mục/nút xem thêm — `kb_mail_page`, `cb_more` | `MAIL_PAGE=10`; lấy trực tiếp cửa sổ kế tiếp | Đã có; không tải lại toàn bộ các trang trước |
| Đọc/code từ nút xoá menu cũ; báo đang đọc rồi kết quả — `cb_read`, `cb_code`, `cb_codes` | Xoá tin tương ứng, trạng thái đọc trễ ngắn rồi sửa bằng kết quả; khi nhanh không cần thêm một request placeholder | Đã khôi phục luồng, giảm request Telegram không cần thiết |
| OTP có định dạng copy được, ngữ cảnh, tiêu đề/người gửi — `_format_code_result` | `format_codes`, entities UTF-16 an toàn; `/code` chọn mã ở thư mới nhất có mã, `/codes` gom các thư có mã | Đã khôi phục |
| Chi tiết mail và tối đa 8 nút liên kết — `_format_mail_detail`, `kb_mail_detail` | `format_detail`; link HTTP(S) được giữ, bỏ trùng, private HTTPS dùng WebApp, nhóm dùng URL | Đã khôi phục |
| Xuất nguyên combo tại chat đang thao tác — `cb_export` | `format_export`; gửi đúng chat/nhóm khởi tạo sau kiểm tra owner | Đã khôi phục; không bắt buộc chuyển sang chat riêng |
| Ghi chú, huỷ, xoá ghi chú và dọn prompt — `cb_note`, `process_note` | `/cancel`/nội dung rỗng quay menu; `/xoa` xoá ghi chú; dọn mọi prompt/tin người dùng khi được phép, kể cả nhánh lỗi | Đã khôi phục; giới hạn ghi chú Telegram 2.000 ký tự |
| `/delmail STT` xoá ngay; nút xoá có xác nhận — `cmd_delmail`, `cb_del_confirm`, `cb_del_ok` | Luồng command và callback giữ riêng đúng hành vi đó; xoá tất cả vẫn xác nhận | Đã khôi phục |
| `/readall` đọc thư mới nhất mỗi tài khoản — `cmd_readall`, `async_read_all_accounts` | Đọc ở nền, thứ tự kết quả theo tài khoản, gửi dần; tối đa 2 lượt I/O bulk chung để dành năng lực đọc tương tác | Đã có; cách chia/gửi kết quả cải thiện thay vì đợi mọi tài khoản |
| Huỷ FSM — các handler `/cancel` | Huỷ nhập/ghi chú; bổ sung huỷ `/readall`, chờ lượt đang chạy lưu token xoay vòng trước khi kết thúc | Giữ chức năng cũ, thêm huỷ quét |

“Nhập nhiều tài khoản” có nghĩa **nhiều dòng, mỗi dòng một tài khoản**. V1 `_import_credentials_text` chuẩn hoá toàn văn bản rồi `split("\n")`, sau đó tách từng dòng bằng `|`; không tự đoán nhiều combo nối chung một dòng bằng khoảng trắng/dấu chấm phẩy. Rust giữ quy tắc xuống dòng này, không bổ sung tách mơ hồ có thể làm hỏng token.

Regression Bot API loopback kiểm tra payload Telegram thực tế cho TTL 60 giây của mọi phần thông tin nhóm (tin riêng được giữ), dọn command cả khi handler lỗi, nhiều prompt ghi chú, `/listmail` trên 10.000 account với keyboard chỉ ở phần cuối, và file lỗi MIME/tải thất bại vẫn giữ FSM để gửi lại. Khi tải thành công, bot dọn file/status theo luồng và tái dùng tin tiến độ; retry edit bị rate limit không gửi trùng tin bằng fallback.

## Mail, OTP và trang xem thư

| Chức năng v1 / bằng chứng | Bản Rust hiện tại | Trạng thái |
|---|---|---|
| Đổi refresh token kế thừa quyền trước — `graph_api.py::exchange_refresh_token` | OAuth không gửi scope ở lần đầu; chỉ xin scope cụ thể khi cần, không vứt token kế thừa đang dùng được | Đã khôi phục; mock Graph/Outlook/IMAP và probe thực tế |
| Graph, Outlook REST, IMAP fallback — `graph_api.py`, `imap_reader.py` | Ba đường đọc được giữ, retry có giới hạn; lỗi grant bị thu hồi/throttling không thử vòng lặp mọi giao thức | Đã có |
| Graph `/me/messages`, IMAP INBOX — `_fetch_graph_messages`, IMAP reader | Giữ đúng phạm vi thư mục này | Đã có; không đổi Graph sang chỉ Inbox |
| Thư mới nhất, sender/subject/date/body, xem chi tiết — service/API/IMAP | `MailService::read/read_page/detail/read_codes`; UIDVALIDITY+UID cho IMAP, fetch cửa sổ và body đúng nhu cầu; không giới hạn tuỳ ý ở offset 1.000 | Đã có; thư có attachment lớn lấy riêng phần text khi raw bị cắt, xem giới hạn bên dưới |
| Nhận diện OTP — `code_extractor.py::find_best_code` | `src/otp.rs`: ưu tiên ngữ cảnh Việt → Anh → đảo chiều, danh sách loại trừ, loại năm/ngày/chuỗi lặp, giữ mã cách/gạch và bỏ tiền tố thương hiệu | 41 fixture tạo từ extractor Python gốc đạt; sửa riêng một số lỗi regex nhận cả câu thay vì mã |
| HTML mail giữ CSS, hình ảnh, head/style, bảng — `templates/mail/view.html` | `mail_ui.rs` dùng parser giữ cấu trúc HTML/CSS và ảnh HTTP(S)/data, iframe sandbox; không dùng sanitizer loại bỏ layout nữa | Đã khôi phục; browser kiểm tra CSS/ảnh desktop và mobile |
| Liên kết ra tab mới, base URL — `web/views.py::_force_links_new_tab` | Giữ base href hợp lệ, ép `_blank`, `noopener noreferrer`; sandbox cho popup ra ngoài | Đã khôi phục |
| Copy OTP, metadata, giao diện sáng/tối, Telegram ready/expand — template v1 | `mail_ui.rs`, `mail_view.css`, `mail_view.js`; Clipboard API và fallback, Telegram WebApp ready/expand | Đã khôi phục; kiểm tra nút Copy trong trình duyệt |
| Link ký có hạn 30 phút và account ownership — `web/views.py::mail_view` | HMAC có purpose/expiry, kiểm tra account/user; kiểm tra lại quyền hiện tại | Đã có; chữ ký cũ Django không được nhận |
| Trạng thái lỗi trang thư — `web/views.py::mail_view` | Thiếu/rỗng token: 400; chữ ký sai/hết hạn: 403; account đã xoá/không thuộc owner: 404; quyền hiện tại bị thu hồi: 403; lỗi đọc provider: 502 | Regression HTTP không gọi Microsoft ở các nhánh từ chối trước mạng; lỗi kích thước/body có thông báo cố định an toàn |

Email chạy trong iframe opaque, không cấp scripts/same-origin. Script, object, frame lồng và form thực thi bị chặn; tài nguyên ảnh/CSS ngoài vẫn được phép như trang v1. Trình duyệt có thể chặn tài nguyên HTTP khi trang ngoài dùng HTTPS. Mã `<script>` nằm trong email không phải chức năng cần thực thi để đọc thư.

## Quản trị: giữ chức năng, dùng giao diện mới

Nguồn v1: các lớp `BotAdmin`, `TelegramUserAdmin`, `MailAccountAdmin`, `FeatureAdmin`, `BotSettingAdmin`, `UserPermissionAdmin` trong `core/admin.py`. Bản Rust: `src/admin_management.rs`, đặt sau kiểm tra đăng nhập/CSRF của `src/web.rs`.

| Nhóm | Chức năng hiện có |
|---|---|
| Bot | Thêm/sửa tên, token, mô tả, bật/tắt; gắn/sửa/xoá từng tính năng; kiểm tra kết nối với kết quả riêng từng bot và getMe username/tên/Telegram ID; xem ngày tạo; xoá; tìm tên/mô tả/lọc trạng thái; bật/tắt/kiểm tra/xoá hàng loạt |
| Người dùng | Thêm/sửa Telegram ID, username, tên, `is_admin`, `is_banned`; quyền đọc mail; ngày tạo/hoạt động gần nhất chỉ đọc; liên kết tài khoản/permission; tìm/lọc vai trò/chặn/ID nội bộ; ban/unban, cấp/bỏ admin, cấp/từ chối mọi tính năng và xoá hàng loạt |
| Tài khoản | Thêm bản ghi mới giữ email trùng; sửa chính xác ID/owner/email/client/tenant/token/ghi chú/raw; xem ngày thêm; xoá; tìm email/ghi chú/username/Telegram ID; lọc user/tenant; xoá hàng loạt; upsert theo email là tác vụ riêng được giải thích |
| Tính năng | Thêm/sửa tên/mô tả/trạng thái; đổi tên giữ liên kết bot/quyền; xoá kèm liên kết; tìm/lọc, bật/tắt/xoá hàng loạt |
| Phân quyền | Thêm/sửa/xoá user-feature; tìm/lọc user/feature/allowed; cho phép/từ chối/xoá hàng loạt; ma trận 25 người dùng mỗi trang, mặc định cho phép khi chưa có bản ghi |
| Cấu hình | Thêm/sửa/đổi tên/xoá key/value/category/description/is_secret; tìm/lọc; giá trị bí mật không đổ vào HTML; để trống giữ bí mật hiện tại, có thao tác xoá riêng |

Xoá có transaction và xoá bản ghi liên quan theo quan hệ Django, kể cả database cũ không khai báo `ON DELETE CASCADE`. Mật khẩu/token/raw input không được đổ sẵn vào danh sách; có thể thay mới hoặc giữ nguyên. Các giới hạn cấu hình dành riêng cho runtime vẫn được kiểm tra; HTTP public không được nhận, ngoại trừ localhost/loopback cho môi trường local.

Timestamp quản trị hiển thị UTC+7 như `TIME_ZONE="Asia/Ho_Chi_Minh"` của v1 và không trở thành trường sửa dữ liệu. Tác vụ kiểm tra bot không đưa token hoặc toàn bộ response Telegram ra màn hình. Cấu hình hỗ trợ xoá từng key; không sao chép action xoá nhiều key mặc định của widget Django.

Giao diện không sao chép màn hình lịch sử chỉnh sửa, widget raw-ID hay cơ chế tài khoản quản trị/Django session. Trang `/setup` tạo superuser v1 được thay bằng cấu hình mật khẩu quản trị đã được yêu cầu. Không có bộ chạy tính năng mới chỉ bằng cách thêm tên feature: registry v1 trong ZIP cũng chỉ đăng ký handler `readmail`.

## Những khác biệt vận hành còn giữ

- Menu tài khoản 15 mục/trang, danh sách quản trị 25 bản ghi/trang, ma trận quyền 25 người dùng/trang. Bộ lọc được giữ khi chuyển trang. Không dựng bàn phím/bảng chứa mọi credential của một user.
- Các nút Telegram cũ và link đã ký bằng Django không tương thích định dạng mới: gửi `/menu` và mở lại mail để tạo link mới. Phiên đăng nhập Django cần đăng nhập lại.
- Callback mới có owner; token web kiểm tra lại quyền hiện tại. Đây là kiểm tra bổ sung, không chuyển quyền sở hữu dữ liệu.
- Nhập tối đa 2 MiB/10.000 dòng. Theo yêu cầu mới, Telegram kiểm tra hộp thư trước rồi lưu từng dòng thành công theo thứ tự; những dòng đã lưu được giữ khi dòng khác lỗi hoặc người dùng huỷ. Dòng chưa kiểm tra/kiểm tra lỗi không được lưu. API chèn batch vẫn có transaction nguyên tử; admin upsert có transaction riêng. Không in lại dòng lỗi chứa mật khẩu/token.
- Ghi chú Telegram tối đa 2.000 ký tự. Mỗi lượt đọc tối đa 50 thư hiển thị, có thể lấy thêm một thư để xác định còn trang sau; không còn giới hạn offset 1.000 thư. Không có chức năng tải attachment riêng.
- IMAP lấy prefix raw 128 KiB khi liệt kê/tìm mã, 2 MiB khi xem chi tiết, kèm kích thước thực. Khi chi tiết hoặc quét mã cần phần còn thiếu, dùng BODYSTRUCTURE để lấy riêng phần text không phải attachment; danh sách chỉ fallback khi prefix chưa có body hiển thị. Nhờ đó attachment lớn không làm mất text nằm phía sau. Fallback giới hạn header 64 KiB, 32 phần text/độ sâu 32, tổng text mã hoá 4 MiB và text giải mã 2 MiB. Với detail/tìm mã, dữ liệu thiếu/vượt giới hạn trả thông báo an toàn thay vì giả vờ đã đọc đủ. Với danh sách thường, lỗi lấy preview bổ sung giữ lại header/preview sẵn có và các thư khác, bỏ các lượt bổ sung còn lại rồi đóng socket; không đưa kết nối có thể còn response dở về pool. Response REST tối đa 4 MiB. Riêng IMAP, danh sách/tìm mã chỉ giữ snippet, OTP và context sau khi quét; detail giữ HTML trong giới hạn. Kết quả tìm mã Graph vẫn giữ body trong giới hạn response 4 MiB.
- Mỗi thao tác mail có deadline 40 giây tính cả chờ hàng đợi; request mạng mặc định 12 giây. Cache account/token có giới hạn; IMAP giữ tối đa 32 session rảnh trong 90 giây, không trả lại session đã huỷ/đọc dở vào pool.
- Worker 4–100, refresh token 1–50, chu kỳ bot 3–3.600 giây. Mức worker tối thiểu 4 giữ phần năng lực đọc tương tác khi chạy bulk. V1 cho worker từ 1; đây là giới hạn vận hành có chủ ý.
- Khi thiếu cấu hình, Rust dùng worker/token mặc định 16/4; v1 dùng 10/4. Mọi giá trị đang có trong database được giữ, không reset khi khởi động. Default readmail/setting bị xoá được tạo lại khi chạy ứng dụng như v1; `--migrate-only` không gọi bước này.
- `/readall` tối đa hai job đồng thời và hai I/O bulk chung; kết quả được gửi dần, hỗ trợ huỷ. Không cố khôi phục hàng đợi không giới hạn hay chờ mọi tài khoản như v1.
- Form nhập/ghi chú hết hạn sau 30 phút; cache và job đang chạy nằm trong bộ nhớ với giới hạn/TTL, không tiếp tục công việc cũ sau khi tiến trình khởi động lại. Người dùng mở lại thao tác khi form hết hạn.
- Refresh token xoay vòng được ghi CAS về database, kể cả lỗi/huỷ sau khi đã đổi token; `raw_input` không bị token rotation sửa lại: Telegram lưu dòng đã qua chuẩn hoá như v1; admin giữ dòng raw được cung cấp hoặc combo dựng từ các trường gốc trước chuẩn hoá.
- Lỗi OTP v1 nhận chuỗi như “Your code is” hoặc “is G-123456” được sửa để trả mã, có test riêng. Không khôi phục các lỗi này chỉ để cho output giống bug cũ.
- V1 có nhánh `get_bot_feature_names` trả rỗng → `_start_bot` truyền `None` → `setup_bot` nạp mọi handler, khiến tắt hết feature của bot lại bật readmail. Rust giữ trạng thái tắt rõ ràng; không phục hồi lỗi này. Registry gốc chỉ có readmail, nên thêm tên feature trong admin không tự tạo mã thực thi mới ở cả hai bản.

## Yêu cầu bổ sung: kiểm tra hộp thư trước khi lưu

Đây là thay đổi mới theo yêu cầu, khác v1 vốn lưu combo trước khi biết có đọc mail được hay không.

- Telegram `/them`/`/addmail`, nhập TXT và nhập qua nút menu cùng dùng `MailService::validate_account`. Có tiến độ kiểm tra/thành công/lỗi theo số dòng; không gửi lại combo chứa credential. Dòng trùng hợp lệ vẫn tạo bản ghi riêng, có thể dùng chung kết quả kiểm tra của cùng bộ credential trong một lượt nhập.
- Admin **Thêm tài khoản**, **Cập nhật theo email**, và **Chỉnh sửa tài khoản khi đổi email/token/client/tenant** đều kiểm tra trước mọi SQL ghi. Lỗi kiểm tra không sửa credential, ghi chú, raw input hay chủ sở hữu hiện tại. Sửa riêng ghi chú/raw input/chủ sở hữu không gọi Microsoft.
- Kiểm tra thực tế khả năng truy cập mailbox, không chỉ đổi token thành công: REST lấy tối đa một ID thư, IMAP xác thực và mở INBOX. Hộp thư trống vẫn hợp lệ. Không cần tải nội dung thư/OTP để kiểm tra.
- Token xoay vòng trả về khi kiểm tra thành công được lưu; `raw_input` không bị thay bằng token mới. Telegram giữ hành vi v1: raw là dòng sau chuẩn hoá toàn dòng; admin giữ nguyên raw được cung cấp hoặc các trường gốc trước chuẩn hoá khi dựng combo. Admin edit có điều kiện CAS để kết quả kiểm tra chậm không ghi đè credential vừa đổi bởi lượt khác.
- Lỗi hiển thị phân biệt credential hết hạn/sai, thiếu quyền, throttling, mạng, timeout và chưa xác định. Chỉ thông báo an toàn được đưa ra UI; không đưa response Microsoft, token hay combo vào HTML. Throttling/mạng/timeout có nghĩa **chưa xác minh được, thử lại sau**, không kết luận mailbox hỏng vĩnh viễn.
- Validation và `/readall` dùng chung tối đa hai I/O nền; đọc tương tác giữ phần năng lực riêng. Kiểm tra có deadline và cache trạng thái token tạm có giới hạn/TTL, không lưu mailbox mới vào database trước thành công.
- Admin hiển thị “kiểm tra trước khi lưu”, trạng thái chờ và khoá nút submit trong lúc xử lý. Khi lỗi form được dựng lại với các ô secret trống. Telegram cho huỷ kiểm tra; không bắt đầu các dòng còn lại sau huỷ.

## Định dạng Telegram và chuẩn hoá ký tự trong credential

Người dùng đã làm rõ rằng họ bấm nút **Bold/Italic có sẵn của Telegram**. Đây là metadata `entities`/`caption_entities`; text chứa mail/token vẫn là chuỗi gốc. Bot đọc text trực tiếp, không dựng lại Markdown rồi parse credential. Regression xác nhận Bold/Italic không sửa token, dấu `!*$` hoặc các dấu `**` nếu chúng thật sự là ký tự trong token. Vì vậy chưa có bằng chứng rằng nút Bold/Italic gốc là nguyên nhân tài khoản bị từ chối, và không gọi thay đổi NFKC là bản sửa nguyên nhân đó.

Chuẩn hoá bên dưới khắc phục trường hợp khác: dán chữ Unicode trang trí/fullwidth hoặc ký tự vô hình, cùng khoảng trống trong đường admin vốn kiểm tra độ dài trước chuẩn hoá.

`src/credential_text.rs` là bộ chuẩn hoá dùng chung. NFKC chuyển các chữ toán học đậm/nghiêng và chữ fullwidth về dạng tương thích; bỏ đúng các ký tự điều khiển vô hình đã định nghĩa. Không chuyển hoa/thường, không xoá dấu câu `!*$+/_=-`, không xoá dấu kết hợp một cách tuỳ tiện.

Admin chuẩn hoá email/refresh token/client ID/tenant **trước** kiểm tra độ dài/cú pháp, so sánh thay đổi, xác thực mailbox và ghi credential. Note, tên hiển thị và raw input không bị chuẩn hoá theo. Chỉnh sửa với kiểu chữ khác nhưng cùng credential chuẩn sẽ không gọi Microsoft; so sánh cũng dùng bản chuẩn của credential cũ, không tự sửa hàng loạt dữ liệu cũ.

Validator chuẩn hoá một lần nữa để các đường gọi cùng nhận credential chuẩn. Telegram chuẩn hoá dòng combo trước parser như v1, vì vậy raw xuất qua Telegram là dòng đã chuẩn hoá; không hứa giữ từng byte kiểu chữ người dùng đã dán. Admin giữ nguyên raw được nhập hoặc combo dựng từ trường gốc trước chuẩn hoá. Token xoay vòng chỉ đổi trường xác thực, không thay raw đã lưu.

Regression PostgreSQL mới kiểm tra mathematical bold, italic và fullwidth trên create/upsert/edit; client 100 ký tự đậm có 400 byte trước chuẩn hoá được nhận đúng; token có `!*$+/-_` tới mock nguyên vẹn và token xoay vòng được lưu. Kiểm tra thêm note/raw admin giữ nguyên, styled alias không tạo request mạng thừa và không tự viết lại credential cũ.

## Bằng chứng và giới hạn kiểm chứng

`tests/database.rs` có 14 integration tests được đánh dấu `ignored`, chạy trên PostgreSQL thật trong schema biệt lập: migration/ID/trùng, admin upsert nguyên tử, Telegram append/trật tự/rollback/đồng thời, owner/quyền/CAS, 10.000 tài khoản/index/page, URL DB-first, login/cookie/CSRF/đổi mật khẩu, startup binary, startup default idempotent, mã lỗi link mail và admin CRUD/matrix/secret/cascade/timestamp. Lượt tổng hợp cuối đạt 14/14 trong 5,80 giây. Test HTTP tạo/cập nhật tài khoản chỉ gọi mock Microsoft trên loopback, không gửi credential tổng hợp tới Microsoft thật.

Source cuối đạt **106 unit/mock tests, 3 tests của example và 14 PostgreSQL integration tests**; fmt đạt, clippy sạch, kiểm tra trực tiếp `cargo +1.88.0 check --locked --all-targets` và build Linux tĩnh đều thành công. Regression cuối đảm bảo lỗi preview tuỳ chọn không làm mất cả danh sách và kết nối lỗi không quay lại pool; nhận đúng literal hoàn chỉnh dù RFC822.SIZE cũ/sai và giải mã HTML đúng charset/encoding khi máy chủ bỏ header MIME riêng. Các test Telegram dùng dữ liệu tổng hợp để kiểm tra parser, entity UTF-16, export cùng chat, thứ tự/giới hạn bulk, huỷ và ghi token; test mail dùng HTTP/IMAP mock để kiểm tra pooling, fallback, rotation và cửa sổ fetch. Không coi test mock là xác nhận mọi kiểu tài khoản Microsoft ngoài thực tế. Kết quả và số đo chi tiết ở [KIEM_THU.md](KIEM_THU.md).

Đã kiểm tra browser trang mail trên desktop/mobile với ảnh, CSS, link tab mới và Copy; trang quản trị mới có desktop/mobile, bộ lọc, sửa tài khoản và ma trận quyền. Probe thực tế chỉ ghi thời gian/trạng thái/provider, không ghi email, ID, token, nội dung hoặc OTP. Kết quả kiểm thử cuối và trạng thái triển khai xem [KIEM_THU.md](KIEM_THU.md). Chức năng gửi/xoá Telegram vẫn phụ thuộc quyền bot trong chat; HTML tài nguyên ngoài phụ thuộc máy chủ nguồn/trình duyệt.

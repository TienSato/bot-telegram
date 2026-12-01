# Vì sao bản Python chậm khi có nhiều tài khoản?

Phần chẩn đoán độ trễ dựa trên source trong `bot-telegram-main.zip`; chưa có phép đo đối chiếu Python/Rust trên production. Những điểm dưới đây là hành vi xác nhận được trong code; mức đóng góp vào độ trễ thực tế cần đo trên máy chủ. Chưa có căn cứ để kết luận nguyên nhân chính là tốc độ thực thi Python. Đã có số đo truy vấn database và mẫu nhỏ backend Rust trước/sau tối ưu IMAP, với phạm vi riêng bên dưới. Kiểm thử và trạng thái triển khai mới nhất được ghi trong [KIEM_THU.md](KIEM_THU.md).

## Các nút thắt thấy trực tiếp trong source

| Vấn đề | Vị trí trong source Python | Tác động |
| --- | --- | --- |
| Đọc toàn bộ tài khoản chỉ để chọn một tài khoản | `core/db.py:129–136`, `features/readmail/handlers.py:1081–1089`, lệnh `/mail` tại `:844` | Mỗi lần bấm đọc mail lại tải mọi dòng, gồm cả refresh token và nguyên văn combo. Chi phí tăng theo số tài khoản người dùng, dù chỉ đọc một hộp thư. Đây là điểm khớp trực tiếp nhất với triệu chứng “xóa bớt tài khoản thì nhanh”. |
| Menu không phân trang | `features/readmail/handlers.py:338–362`, `:651–661` | Mỗi tài khoản thêm một nút; mỗi lần nhập xong lại tải toàn bộ danh sách và gửi bàn phím lớn. |
| Nhập hàng loạt thực hiện từng INSERT; không chống nhập trùng | `features/readmail/handlers.py:610–637`, `core/db.py:151–158` | Nhập N dòng tạo N lượt ghi nối tiếp. Nhập lại cùng combo tiếp tục tăng số dòng và làm hai vấn đề trên nặng hơn. |
| Hàng đợi đọc mail dùng chung, không giới hạn số công việc chờ | `features/readmail/service.py:24–25`, `:230–242` | `/readall` đưa toàn bộ tài khoản vào executor, mặc định chỉ 10 worker. Một đợt lớn có thể khiến yêu cầu đọc riêng phải xếp sau nhiều công việc. Kết quả `/readall` chỉ được trả khi mọi công việc kết thúc. |
| Worker bị giữ khi chờ đổi token và retry | `features/readmail/graph_api.py:202`, `:283–296`, `:299–324` | Chỉ 4 lượt đổi token đồng thời; các worker còn lại có thể chờ semaphore. Mỗi HTTP request có timeout 30 giây, một lần đọc có nhiều request nối tiếp và backoff. Thay ngôn ngữ mà giữ cơ chế này vẫn chậm. |
| Fallback nối tiếp qua nhiều giao thức cho mọi lần đọc lỗi | `features/readmail/graph_api.py:492–537`, retry GET tại `:69–75` | Graph → Outlook REST → IMAP; lỗi có thể cộng dồn timeout/retry. Code không nhớ giao thức nào đã hoạt động cho tài khoản đó. |
| IMAP quét danh sách ID của toàn hộp thư, rồi FETCH từng thư | `features/readmail/imap_reader.py:126`, `:137–156`, `:243` | `SEARCH ALL` vẫn lấy toàn bộ ID trước khi cắt N thư cuối; mỗi thư thêm một lượt mạng. Không đặt timeout rõ ràng cho kết nối/đọc IMAP. Nếu “xóa hết mail” là xóa thư trong hộp thư, đây là nhánh cần kiểm tra trước. |
| Một tài khoản có thể chặn đổi token cho mọi tài khoản | `features/readmail/graph_api.py:123–154`, `:219–222`, `:278–280` | Circuit breaker dùng một biến toàn cục. Lỗi AADSTS50196 của một tài khoản ngăn các tài khoản chưa có token cache đổi token trong 90 giây. |

Các chi phí phụ: middleware cập nhật `last_active` mỗi sự kiện và kiểm tra quyền qua nhiều truy vấn (`bot/middlewares.py:62–70`, `core/db.py:194–216`); “Xem thêm” tải lại toàn bộ thư từ đầu tới trang hiện tại (`handlers.py:1376–1377`); cache danh sách thư không có TTL/giới hạn (`handlers.py:79–81`). Token cache thiếu tenant trong khóa, không khóa riêng một tài khoản khi refresh, và không ghi lại refresh token mới về database.

## Những gì cần giữ khi chuyển sang Rust

- Database PostgreSQL, giữ ID và quan hệ ở các bảng `bots`, `bot_features`, `telegram_users`, `mail_accounts`, `features`, `user_permissions`, `bot_settings`.
- Tài khoản mail thuộc người dùng Telegram, được dùng qua các bot; source cũ không gắn tài khoản vào một bot cụ thể. Mỗi truy vấn đọc, sửa, xuất hoặc xóa phải kiểm tra `user_id`, kể cả callback trong nhóm.
- Quyền gồm: người dùng không bị chặn; tính năng bật toàn cục; quyền riêng mặc định cho phép khi không có bản ghi; bot được bật tính năng tương ứng.
- Các lệnh `/them`, `/addmail`, `/menu`, `/listmail`, `/delmail`, `/mail`, `/readall`, `/code`, `/codes`, `/maildetail`, cùng `/start`, `/help`, `/cancel`, ghi chú, xuất tài khoản, nhập file TXT, xác nhận xóa và nút xem thư.
- Định dạng nhập `email|password|refresh_token|client_id[|tenant_id]`, chuẩn hóa Unicode và bỏ ký tự vô hình. Bản cũ xác thực bằng OAuth; trường password không dùng để đăng nhập nhưng vẫn nằm trong `raw_input` để xuất nguyên văn. Vì vậy database và file xuất có chứa thông tin bí mật.
- Multi-bot: thêm/tắt/đổi token và cấu hình tính năng; quản lý người dùng, quyền và cấu hình qua trang quản trị.
- Link xem thư có hạn sử dụng, gắn người dùng/tài khoản/thư. Link đã ký bằng Django và phiên đăng nhập Django có thể cần tạo lại sau khi chuyển runtime; không nên hứa giữ nguyên nếu định dạng chữ ký thay đổi.

## Hướng sửa cấu trúc

1. Callback đọc một tài khoản bằng `WHERE id = ? AND user_id = ?`; chỉ danh sách menu mới phân trang. Không tải token/raw_input khi chỉ hiển thị menu.
2. Thêm index `(user_id, id)` cho danh sách có thứ tự. Foreign key `user_id` của Django đã có index đơn; vấn đề không chỉ là “thiếu index”. ID đơn đã có primary key. Tra số thứ tự bằng `LIMIT 1 OFFSET ?` tránh tải mọi dòng, nhưng offset rất lớn vẫn có chi phí; nút bấm nên dùng ID trực tiếp.
3. **`/them` giữ từng dòng trùng như v1, đồng thời kiểm tra truy cập hộp thư trước khi lưu theo yêu cầu bổ sung.** Tải/kiểm tra chạy nền, credentials giống nhau chỉ kiểm tra một lần trong lô; từng dòng truy cập thành công được ghi dần theo thứ tự với token mới nếu xoay vòng. Dòng lỗi mạng/quyền/xác thực không được thêm; lỗi một dòng hoặc huỷ không rollback phần đã lưu. Không tự gộp/xoá dòng trùng hay đổi credentials dòng cũ. API database vẫn hỗ trợ batch transaction nguyên tử; luồng Telegram gọi ghi tăng dần để không mất toàn bộ kết quả của một lượt kiểm tra dài. Quản trị có thao tác cập nhật theo người dùng + email không phân biệt hoa/thường riêng, giữ ID/ghi chú của các dòng khớp; form sửa theo ID sửa riêng một dòng.
4. Dùng HTTP async và connection pool; giới hạn số tác vụ đọc, số refresh token và hàng đợi. `/readall` có tối đa hai công việc, mỗi công việc chuẩn bị hai lượt đọc và giữ thứ tự kết quả; kiểm tra nhập có tối đa bốn công việc. Cả hai dùng chung tổng I/O nền tối đa hai để giữ slot cho đọc tương tác, với worker chung tối thiểu bốn. Khi huỷ, ngừng lập lịch và xử lý token/kết quả đã xác minh của lượt đang chạy.
5. Đặt deadline cho toàn bộ thao tác, gồm cả thời gian chờ; lỗi một tài khoản chỉ ảnh hưởng tài khoản đó. Tái sử dụng token theo đúng tenant/client/credential, đồng bộ refresh cùng tài khoản, lưu refresh token xoay vòng.
6. IMAP chỉ lấy phạm vi thư gần nhất, dùng UID cho định danh bền hơn sequence number, giới hạn body tải về; Graph chỉ lấy trường và số thư cần thiết. Lỗi quyền/xác thực không nên lặp vô ích.
7. Tái sử dụng phiên IMAP đã xác thực để tránh lặp kết nối TLS và đăng nhập cho mỗi lượt đọc. Pool giữ tối đa 32 phiên nhàn rỗi trong 90 giây; mỗi yêu cầu vẫn đọc trạng thái hộp thư mới bằng `EXAMINE` và lấy thư bằng `FETCH`, không trả kết quả hộp thư cũ từ cache. Phiên lỗi bị loại, kết nối lại có giới hạn.
8. Không đặt HTTP phản hồi callback/tin trạng thái Telegram trước I/O mail. Việc đọc bắt đầu ngay; trạng thái chỉ hiện nếu quá 300 ms, được gửi đồng thời rồi sửa thành kết quả. Định dạng rich entities, menu sửa tại chỗ, mã sao chép được, ngữ cảnh và nút liên kết vẫn giữ luồng v1.

## Kiểm chứng trước khi thay bản đang chạy

Đo riêng thời gian lấy tài khoản, chờ hàng đợi, refresh token, đọc Graph/IMAP và gửi Telegram. So sánh cùng một tài khoản tại 10/1.000/10.000 tài khoản đã lưu, sau đó chạy thêm `/readall` đồng thời. Ghi p50/p95 và số request thực tế, không ghi token, password hoặc nội dung thư. Nếu chỉ truy vấn DB tăng theo N thì sửa lookup/phân trang là trọng tâm; nếu thời gian nằm ở hàng đợi hoặc nhà cung cấp mail thì cần xem concurrency, timeout, mã lỗi và giới hạn dịch vụ.

Các kiểm thử local hoặc mock chỉ xác nhận cấu trúc và hành vi đã mô phỏng; không chứng minh độ trễ Outlook/Telegram thật. Giữ backup database và dừng bot Python trước khi chạy bot Rust với cùng Telegram token để tránh hai tiến trình cùng long-polling.

## Kết quả kiểm thử PostgreSQL thực tế trên máy local

Ngày 01/12/2026, chạy PostgreSQL 16.15 trên máy phát triển, database biệt lập, dữ liệu tổng hợp. Phạm vi kiểm thử gồm các nhóm sau; số lượng và kết quả lần chạy cuối nằm tại [KIEM_THU.md](KIEM_THU.md):

- Migration trên schema kiểu Django với identity ID, không có SQL default của các trường ứng dụng, giữ ID cũ, dòng trùng, cấu hình và quyền cũ; chạy lại migration an toàn.
- API ghi batch nguyên tử: lỗi kiểm tra đầu vào hoặc constraint của database không để lại nửa batch. API append giữ số dòng trùng, casing/raw input; luồng Telegram chỉ gọi API cho dòng đã xác minh. Nhánh upsert quản trị xử lý hai lần cập nhật cùng email đồng thời mà không tạo thêm dòng ngoài ý muốn.
- Cách ly tài khoản giữa hai người dùng, mặc định/quyền riêng/tắt tính năng/chặn người dùng, và cập nhật refresh token kiểu compare-and-swap để phản hồi cũ không ghi đè credential mới.
- 10.000 tài khoản: menu chỉ trả số dòng giới hạn và bốn trường hiển thị (`id/email/note/tenant_id`), truy vấn một tài khoản dùng index, truy vấn theo trang/ID giữ đúng thứ tự.
- HTTP quản trị trên schema cũ: đăng nhập và cookie bảo vệ; chặn thao tác chưa đăng nhập/CSRF sai; danh sách quản trị che credential; tạo/sửa/xoá bot, người dùng, tài khoản, tính năng, quyền và cấu hình; ma trận quyền/liên kết tính năng, lọc/phân trang và thao tác hàng loạt. Combo tài khoản tạo qua admin giữ đúng định dạng nhập lại; link mail giả bị từ chối trước khi gọi nhà cung cấp.
- Đăng nhập bằng mật khẩu mẫu 9 ký tự có `@`, cả `/admin/login` và `/admin/login/`; lỗi 401 và giới hạn 429 giữ lại form trống để thử lại; đổi mật khẩu vô hiệu hóa cookie cũ và chỉ chấp nhận mật khẩu mới. Cookie `Secure` được kiểm tra cả khi HTTPS nằm ở biến môi trường và khi chỉ cấu hình trong database.
- Khởi động binary thực tế bằng `--migrate-only` với mật khẩu mẫu 9 ký tự, xác nhận không còn bị điều kiện tối thiểu 16 ký tự chặn. Dữ liệu kiểm thử dùng mật khẩu tổng hợp, không chứa mật khẩu triển khai.

Phép đo dưới đây so sánh hai kiểu **truy vấn database**, mỗi điểm là thời gian trung bình của 10 lượt nối tiếp. Cả hai được gọi từ cùng chương trình Rust để tách ảnh hưởng của truy vấn; đây không phải benchmark Python so với Rust. Mỗi tài khoản có 1.000 byte refresh token và 1.100 byte raw input tổng hợp.

| Số tài khoản của một người dùng | Lấy đúng một tài khoản | Tải toàn danh sách như đường xử lý cũ | Riêng token + raw input tải mỗi lần ở kiểu cũ |
| ---: | ---: | ---: | ---: |
| 10 | 0,208 ms | 0,230 ms | 21 KB |
| 1.000 | 0,172 ms | 3,698 ms | 2,1 MB |
| 10.000 | 0,242 ms | 35,010 ms | 21 MB |

Ở 10.000 tài khoản, `EXPLAIN ANALYZE` của truy vấn một tài khoản dùng `Index Scan` trên `mail_accounts_user_id_id_idx`, trả đúng 1 dòng, chạm 3 block cache; thời gian phía PostgreSQL là 0,011 ms trong lần đo này. Chênh lệch thực tế còn tùy máy chủ, mạng tới database, độ dài token, cache và tải đồng thời. Phép đo không bao gồm Python ORM, thời gian refresh OAuth, đọc Outlook/IMAP hoặc gọi Telegram; không dùng các con số này để hứa bot thực tế nhanh hơn cùng tỷ lệ.

Chạy lại bằng database kiểm thử riêng:

```sh
TEST_DATABASE_URL=postgresql://USER@127.0.0.1:5432/TEST_DB \
  cargo test --test database -- --ignored --test-threads=1 --nocapture
```

Mỗi bài tạo schema mới có tên riêng rồi xóa schema đó khi hoàn thành. Các bài được đánh dấu `ignored` để `cargo test` thông thường không tự kết nối database.

## Mẫu đo backend Rust trước/sau tối ưu IMAP

Đo trên cùng một tài khoản mail thật do người dùng cung cấp, so sánh Rust trước và sau khi thêm tái sử dụng phiên IMAP:

| Thao tác | Trước | Sau |
| --- | ---: | ---: |
| Đọc đầu tiên khi chưa có phiên | 1.781 ms | 1.790 ms |
| Đọc lại, trung bình mẫu đo | 1.339 ms | 501,5 ms |
| Xem chi tiết | 1.256 ms | 457 ms |
| Lấy mã | 1.316 ms | 535 ms |

Trong mẫu này, đọc lại giảm khoảng 62,5%, còn đọc đầu tiên gần như không đổi. Kết quả phù hợp với việc bỏ chi phí nối TLS/xác thực lại khi đã có phiên sử dụng được. Đây là mẫu nhỏ trên một tài khoản, đo backend; không bao gồm gửi Telegram, không phải so sánh Python/Rust và không đại diện p50/p95 dưới tải production. Cần đo nhiều tài khoản và tải đồng thời để đánh giá rộng hơn.

## Thay đổi hành vi đọc thư cần biết

Graph giữ endpoint `/me/messages` như bản cũ, có thể bao gồm thư ở nhiều thư mục; IMAP đọc **INBOX**. Đổi token trước tiên không gửi `scope` để giữ quyền đã được cấp như bản Python; chọn Graph, Outlook REST hoặc IMAP theo quyền token. Fallback Outlook REST có giới hạn được giữ để tương thích tài khoản cũ; yêu cầu thêm scope không được làm mất token kế thừa còn dùng được. Lỗi throttling được giữ nguyên thời gian chờ, không tiếp tục thử giao thức khác vô ích. IMAP lấy tối đa 128 KiB mỗi thư khi liệt kê và 2 MiB khi xem chi tiết; nội dung vượt giới hạn có thể bị cắt, chưa hỗ trợ tải file đính kèm. Graph giới hạn response 4 MiB; lệnh lấy mã đọc thêm body, còn danh sách chỉ lấy preview. ID IMAP dùng UIDVALIDITY + UID thay cho số thứ tự thay đổi khi thư bị xóa. Danh sách lấy tối đa 50 thư mỗi lần (thêm một dòng nội bộ để xác định có trang tiếp), không còn giới hạn cứng 1.000 vị trí khi duyệt tiếp; mỗi trang vẫn được giới hạn số thư và kiểm tra tràn số.

Các giới hạn worker/token được đọc lại từ database mỗi 30 giây, không cần khởi động lại. Khi giảm giới hạn, tác vụ đang chạy hoàn tất trước khi thu hồi đủ slot. `PUBLIC_BASE_URL` không rỗng trong database được ưu tiên hơn biến môi trường; supervisor cập nhật bot theo chu kỳ khi URL thay đổi.

MIME có cả plain text và HTML ưu tiên phần HTML để giữ kiểu trình bày. Webview giữ CSS, ảnh hợp lệ, cấu trúc bảng và liên kết trong iframe sandbox, chặn mã thực thi/form, có nút Copy và Telegram WebApp `ready`/`expand`. Telegram vẫn hiển thị văn bản có entities định dạng, OTP/ngữ cảnh và nút liên kết. Xuất tài khoản do chủ sở hữu yêu cầu trả về đúng chat/nhóm như v1; kiểm tra quyền sở hữu vẫn áp dụng.

Link mail, nút Telegram và phiên quản trị cũ phải mở/tạo/đăng nhập lại sau khi chuyển từ Django. Chi tiết hành vi đã khôi phục và khác biệt còn lại nằm trong [TELEGRAM.md](TELEGRAM.md) và [PARITY_V1.md](PARITY_V1.md).

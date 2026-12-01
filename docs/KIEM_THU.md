# Kiểm thử bản bàn giao — 01/12/2026

Môi trường tự động: macOS ARM64, Rust 1.97.1, PostgreSQL 16.15, database kiểm thử biệt lập. Unit/mock/integration dùng dữ liệu tổng hợp; probe mail thực tế được ghi riêng, không ghi email, ID, token, mật khẩu, OTP hoặc nội dung thư.

## Rà soát v1 độc lập trước lần bàn giao cuối

Đối chiếu trực tiếp các hàm của [source v1 cố định tại commit `801c0310`](https://github.com/TienSato/bot-telegram/tree/801c0310c9733ef59324f1610f70c11dc143b627), không dựa riêng vào checklist cũ. Bản sửa cuối bổ sung default còn thiếu mỗi lần khởi động nhưng giữ giá trị hiện có; giữ chu kỳ bot hợp lệ trước khi cấu hình mới sai; tenant trong menu tài khoản; timestamp quản trị; kết quả kiểm tra từng bot; HTTP 404/403 đúng cho mail đã xoá hoặc quyền bị thu hồi. Chi tiết kiểm kê 19 helper database, bảy model và nhóm action quản trị nằm trong [PARITY_V1.md](PARITY_V1.md).

Source cuối đạt **106/106 unit/mock tests, 3/3 tests của example và 14/14 PostgreSQL integration tests**: tổng cộng **123 test đạt**, không có test thất bại. Unit/mock chạy trong 2,90 giây; PostgreSQL trong 5,80 giây. Hai regression database mới kiểm tra startup default idempotent/migration-only không reseed, và link mail từ chối trước mạng với đúng mã HTTP; test admin bổ sung timestamp UTC+7 chỉ đọc. Không truy cập Microsoft trong các test này. Số 89/12 bên dưới thuộc bản kiểm tra nhập đã triển khai trước đó, không phải tổng cuối.

Trên đúng source cuối, `cargo fmt --all -- --check` đạt; `cargo clippy --locked --all-targets -- -D warnings` sạch (10,00 giây); build Linux x86_64 musl release đạt (63,65 giây tính cả lệnh build). Regression mới xác nhận lỗi lấy preview IMAP tuỳ chọn không làm mất danh sách/header hoặc thư khác; socket được đóng, không tái sử dụng sau lỗi. Detail/tìm mã cần body đầy đủ vẫn trả lỗi an toàn. Cấu hình Compose cũng được kiểm tra: image prebuilt khớp tag, database có healthcheck và bot chờ database sẵn sàng.

Probe mail thật trước triển khai phát hiện RFC822.SIZE có thể báo 67.510 byte trong khi literal hoàn chỉnh chỉ có 19.325 byte. Bản cuối dùng quy tắc partial fetch của [RFC 3501 §6.4.5](https://www.rfc-editor.org/rfc/rfc3501#section-6.4.5): literal ngắn hơn số byte yêu cầu đã chạm cuối nội dung, không buộc bằng kích thước quảng bá. Khi máy chủ bỏ header `.MIME` của một phần nhưng trả body, bộ đọc dùng subtype/charset/encoding đã kiểm tra từ BODYSTRUCTURE. Regression bổ sung cả detail/code với SIZE sai và HTML Base64 Windows-1252 thiếu MIME header; không in raw provider error hoặc nội dung thư vào log chẩn đoán.

`cargo +1.88.0 check --locked --all-targets` đạt trên source cuối trong **2,53 giây** (lượt đầu đầy đủ: 29,32 giây), xác nhận trực tiếp compiler được ghim trong Dockerfile. Thời gian này là thời gian incremental check, không dùng làm benchmark build sạch.

## Cập nhật kiểm tra hộp thư trước khi lưu

Bản source kiểm tra trước khi thêm/cập nhật tài khoản đã đạt **12/12 PostgreSQL integration tests trong 5,73 giây**. Test mới xác nhận: lỗi validation không thêm hoặc thay đổi dữ liệu cũ; thông báo đúng nhóm lỗi nhưng không lộ provider response/credential; hộp thư trống được chấp nhận; token xoay vòng được lưu nhưng raw input giữ nguyên; đổi credential được kiểm tra; sửa ghi chú/chủ sở hữu không gọi mạng. Các test HTTP tạo/sửa/upsert đều dùng mock Microsoft trên loopback, không gọi dịch vụ thật. Hook endpoint chỉ có ở debug build, bắt buộc địa chỉ loopback HTTP; các test liên quan được guard để release build không cần hook này.

Vòng kiểm tra bản nhập trước đợt rà cuối, gồm chuẩn hoá Unicode và metadata Bold/Italic của Telegram, đạt **89/89 unit/mock tests trong 2,86 giây**, `cargo clippy --locked --all-targets -- -D warnings` sạch trong **3,86 giây**, và `cargo fmt --all -- --check` đạt. JavaScript chờ/khóa nút submit đã qua `node --check`. Regression PostgreSQL về kiểu chữ mới đã đạt: admin nhận chữ mathematical bold/italic/fullwidth, chuẩn hoá trước kiểm tra độ dài và trước xác thực, giữ case/dấu `!*$+/-_`, lưu token xoay vòng/canonical fields, giữ nguyên note/raw và bỏ qua mạng cho styled alias của credential không đổi. Bộ chuẩn hoá dùng chung có test riêng. Người dùng xác nhận dùng nút Bold/Italic gốc của Telegram: regression metadata chứng minh text/token không đổi; chưa có bằng chứng định dạng gốc là nguyên nhân lỗi nhập. NFKC bổ sung xử lý chữ Unicode dán vào và ký tự vô hình, không được mô tả như sửa lỗi Bold/Italic gốc. Telegram raw giữ hành vi v1 (dòng sau chuẩn hoá); admin raw giữ trường gốc đã nhận. Build Linux release x86_64 musl đạt trong 49,27 giây; bản kiểm tra nhập đã triển khai và được xác minh riêng ở cuối tài liệu. Kết quả 69 tests và bản triển khai v1 bên dưới thuộc bản trước kiểm tra nhập.

## Kết quả kiểm tra source khôi phục luồng v1

| Kiểm tra | Kết quả đã ghi nhận |
|---|---|
| `cargo fmt --all -- --check` | Đạt ở vòng kiểm tra tổng hợp |
| `cargo test --locked --lib` | 69/69 unit/mock tests đạt trong 1,02 giây, gồm hiển thị `/features` tổng quát |
| `TEST_DATABASE_URL=… cargo test --test database --locked -- --ignored --test-threads=1` | 10/10 integration tests đạt trong 5,57 giây; regression liên kết đúng chủ tài khoản chạy lại và đạt trong 0,09 giây |
| `cargo clippy --all-targets --locked -- -D warnings` | Đạt trong 2,27 giây, không cảnh báo |
| `cargo check --locked --all-targets` | Đạt sau chỉnh parse cấu hình có khoảng trắng và mô tả hot reload |
| Trang mail trong trình duyệt | CSS, ảnh ngoài, liên kết mở tab mới và Copy OTP đạt trên desktop/mobile |
| Quản trị trong trình duyệt | Desktop ma trận quyền; điện thoại 375 px tài khoản, lọc, chỉnh sửa; không ghi nhận lỗi JavaScript trong các thao tác được kiểm tra |
| Build Linux x86_64 musl release bằng `cargo zigbuild --locked` | Đạt trong 49,25 giây; binary tĩnh, SHA-256 khớp bản upload VPS |
| Probe backend trước/sau cùng VPS | 8/8 thao tác mỗi bản thành công trên một tài khoản; bảng số đo bên dưới |

Bảng này tách kiểm tra source khỏi cutover production. Bản khôi phục luồng v1 và pooling đã triển khai, xác minh riêng ở phần cuối tài liệu.

## Phạm vi kiểm thử tự động

- **Database:** migration trên schema kiểu Django với bigint identity/FK, thiếu SQL default; giữ ID, tài khoản trùng, cấu hình và quyền. Bài 10.000 tài khoản xác nhận truy vấn một tài khoản dùng index, menu chỉ trả trường hiển thị và số dòng hữu hạn.
- **Nhập tài khoản:** admin upsert có transaction/đồng bộ theo user; Telegram append giữ mọi dòng trùng, thứ tự, raw input và ghi chú cũ. Kiểm tra lỗi đầu vào, lỗi constraint, rollback toàn batch, nhập đồng thời, cách ly user và CAS refresh token.
- **Admin HTTP:** auth/cookie/CSRF; mọi trang mới; CRUD bot/user/account/feature/permission/setting; rename feature giữ liên kết; ma trận/default allow; sửa riêng tài khoản trùng và chuyển owner; tìm/lọc; secret không xuất vào HTML, blank giữ giá trị; reserved setting validation; delete cascade đúng trên FK Django không có `ON DELETE CASCADE`.
- **Đăng nhập:** mật khẩu mẫu 9 ký tự có `@`; URL có/không dấu `/` cuối; lỗi 401/429 vẫn giữ form trống; đổi mật khẩu vô hiệu hoá cookie cũ. Khởi động binary thật với `--migrate-only` xác nhận ngưỡng tối thiểu 8 ký tự. Cookie Secure kiểm tra cho HTTPS từ env và database; URL public ưu tiên database không rỗng.
- **Mail HTTP/IMAP:** grant kế thừa không scope trước; Graph/Outlook/IMAP; không bỏ token hợp lệ khi scope mới bị từ chối; throttling; token rotation; cache/generation; session reuse; giới hạn session rảnh/TTL; timeout, cancellation và invalidation không tái sử dụng socket đọc dở. Server IMAP mô phỏng hộp thư 1.000.000 thư xác nhận fetch đúng cửa sổ/UID, không `SEARCH ALL`. Vòng rà cuối thêm đọc sau offset 1.000, thư có attachment lớn lấy text qua BODYSTRUCTURE, và lỗi body thiếu/vượt giới hạn có thông báo cố định an toàn. Regression cuối phân biệt preview tuỳ chọn lỗi vẫn giữ danh sách và đóng socket, còn detail/tìm mã trả lỗi rõ ràng.
- **OTP:** 41 fixture tổng hợp lấy expected value bằng extractor Python gốc; ưu tiên ngữ cảnh, loại trừ và mã có dấu cách/gạch. Test riêng sửa các trường hợp regex v1 nhận cả câu thay vì mã; không cố tái hiện bug đó.
- **Telegram:** parser Unicode/UTF-16, callback owner, entity copyable/code đúng offset UTF-16, export đúng chat/nhóm, nút detail/link, TTL/cache, đọc bulk thứ tự với tối đa hai I/O chung, huỷ công việc vẫn lưu token xoay vòng, job dừng khi bot dừng.
- **Web:** chữ ký/purpose/hết hạn, escape metadata, bảo toàn HTML/CSS/ảnh cần thiết bên trong sandbox, chặn nội dung thực thi, mở link ngoài, Copy và Telegram WebApp. Kiểm thử không giả định mọi HTML email trên Internet đều giống fixture.

Chi tiết từng chức năng và các giới hạn còn giữ: [PARITY_V1.md](PARITY_V1.md). Phân tích truy vấn chậm và phép đo DB-only: [PHAN_TICH.md](PHAN_TICH.md). Các số DB-only không bao gồm Python ORM, Microsoft hoặc Telegram, không được dùng làm tỷ lệ tăng tốc end-to-end.

## Phép đo backend thật trước/sau pooling IMAP

Cùng VPS, cùng một tài khoản có sẵn trong database; hai binary được chạy riêng với probe tương ứng. Ba tài khoản được cung cấp để thử nhưng chỉ một tài khoản khớp dữ liệu hiện có, nên **chỉ đo một tài khoản**. Mỗi bản thực hiện cold read 5 thư, bốn lần đọc lại, hai lần detail và một lần tìm mã: 8/8 thao tác đều thành công. Probe ghi rotation về DB/fixture bằng CAS sau mỗi thao tác và nạp credential hiện tại cho lượt sau.

| Thao tác | Trước (ms) | Sau (ms) |
|---|---:|---:|
| Đọc 5 thư lần đầu | 1.781 | 1.790 |
| Đọc lại lần 1 | 1.411 | 498 |
| Đọc lại lần 2 | 1.316 | 490 |
| Đọc lại lần 3 | 1.291 | 520 |
| Đọc lại lần 4 | 1.338 | 498 |
| Detail lần 1 | 1.247 | 453 |
| Detail lần 2 | 1.265 | 461 |
| Tìm mã trong 5 thư | 1.316 | 535 |

Trung bình bốn lượt đọc lại: **1.339 → 501,5 ms**, giảm khoảng **62,5%**; hai lượt detail: **1.256 → 457 ms**, giảm khoảng **63,6%**. Lần đọc đầu gần như không đổi. Các số trong bảng là `mail_ms`, không gồm ghi token/CAS hay vòng gửi/nhận Telegram; cold read sau thay đổi có thêm 7 ms lưu token, tổng probe khoảng 1.798 ms. Mỗi lượt vẫn hỏi hộp thư để thấy thư mới; session IMAP được tái sử dụng, không trả lại danh sách mail cũ chỉ để làm số đo thấp hơn.

Một tài khoản/tám thao tác không đủ suy ra p95, tải nhiều người dùng hoặc tốc độ mọi mailbox. Mạng Microsoft, rate limit, dung lượng mail, token/session hết hạn và tải VPS có thể đổi kết quả. Có thể chạy lại bằng `examples/mail_latency_probe.rs`; fixture là file riêng chứa credential, không đưa vào repository hoặc log.

## Kiểm tra vận hành đã có

Khởi động database trống đã migration thành công và `/healthz` trả 200. Tiến trình thứ hai trên cùng database bị từ chối bởi advisory lock. Khi mất đúng PostgreSQL session đang giữ lock, tiến trình tự thoát sau vòng giám sát, không tiếp tục polling dựa trên một connection thay thế.

Triển khai trước đó dùng binary Linux x86_64 musl tĩnh/rustls để tránh compiler và OpenSSL trên VPS ít RAM. Migration/health/đăng nhập/Telegram getMe và getUpdates đầu tiên đều đã được kiểm tra. Bản `rust-mail-ui-20261201T094432Z` đã cutover thành công trước đợt khôi phục v1 này: 95 dòng tài khoản giữ nguyên digest; database và 12 container ứng dụng khác giữ nguyên ID, trạng thái, thời điểm khởi động, số restart. Không thay đổi Nginx/Cloudflare; có dump và image/compose rollback riêng.

Toolchain Rust 1.88 đã được kiểm tra trực tiếp ở đợt rà soát cuối như ghi ở đầu tài liệu. Các mô tả triển khai mới phải dựa trên xác minh image đã chạy, tách biệt với kết quả build và test source.


## Cutover bản khôi phục v1 và tối ưu IMAP

Bản `rust-v1-parity-20261201T100305Z` đã chạy trên VPS. Chỉ tạo lại container `readmail-bot`; health sẵn sàng sau 0,94 giây, Telegram long polling kết nối thành công. Đăng nhập HTTPS công khai bằng mật khẩu đã yêu cầu và bảy trang Tổng quan/Bots/Người dùng/Tài khoản/Tính năng/Phân quyền/Cấu hình đều đạt.

95 dòng tài khoản giữ nguyên digest trước/sau cutover. Container `readmail-db` cùng 12 container ứng dụng khác giữ nguyên ID, thời điểm khởi động, trạng thái và số lần restart. Không thay đổi Nginx/Cloudflare. Có dump database tại thời điểm dừng bot, compose/cấu hình cũ và rollback chỉ riêng bot.

Mở mail thật qua HTTPS origin bằng link ký của mẫu được phép: lần đầu 1.883 ms, lần tiếp theo 478 ms. Cả hai trả HTML với 1 style block, 16 inline styles và 2 ảnh; iframe cách ly, policy cho CSS/ảnh đúng. Mail này không có OTP nên không hiện nút Copy; Copy đã kiểm tra bằng thư tổng hợp có mã trong trình duyệt. Các số đo trang web này tách biệt với probe backend ở trên. Không ghi nội dung mail/token vào kết quả, không gửi tin nhắn thử tới người dùng Telegram thật.

Binary SHA-256: `df1920213ac37140c40fe14d34792a49deda6a9155cbc55ebdeabe156770ae6a`.


## Triển khai kiểm tra kết nối trước khi thêm và chuẩn hoá đầu vào

Bản `rust-validate-import-20261201T102732Z` đã cập nhật riêng `readmail-bot`. Health sẵn sàng sau 0,93 giây; Telegram long polling kết nối thành công. HTTPS công khai, đăng nhập admin và cả bảy tab đều đạt. 96 tài khoản giữ nguyên digest trước/sau cutover; database và 12 container ứng dụng khác giữ nguyên ID, thời gian khởi động, trạng thái và số lần restart. Có backup/rollback riêng, không đổi Nginx/Cloudflare.

Probe trên VPS chọn đúng một tài khoản đã được người dùng cung cấp, biến email/token/client/tenant thành mathematical bold-italic/fullwidth kèm bidi isolates rồi gọi cùng API kiểm tra nhập: chuẩn hoá đúng, kết nối thành công trong 1.921 ms, refresh token mới được ghi CAS; không thêm dòng tài khoản. Token giả cố ý bị từ chối trong 101 ms. Kết quả chỉ ghi trạng thái/thời gian, không ghi email, token hay nội dung thư.

Sau deploy, POST form thêm tài khoản admin với token giả trả HTTP 400, lỗi thông tin đăng nhập cụ thể/an toàn, không echo secret và không thêm dòng; số tài khoản vẫn 96. Test Bold/Italic gốc Telegram xác nhận text/token giống bản không định dạng; không coi kiểm tra Unicode ở trên là chứng minh nút Bold/Italic gốc từng gây lỗi. Không gửi tin nhắn thử cho người dùng Telegram thật.

Binary SHA-256: `93c8a04fd2071c65d480696fd493c8024c5e4613cd139a17eb785fb97978c137`.


## Cutover sau rà soát cuối và kiểm tra IMAP thực tế

Bản `rust-final-audit-20261201T111138Z` đã triển khai riêng container bot sau khi source cuối vượt qua 123 test và probe mail thật **8/8 thao tác thành công**. Trên một tài khoản được cho phép: cold read 1.813 ms, bốn lượt đọc lại 489/522/616/589 ms, hai lượt detail 476/462 ms và tìm mã 513 ms. Các số này là thời gian backend, không gồm Telegram đầu cuối và không đại diện p95/tải nhiều người. Detail trả HTML có style và ảnh; token xoay vòng được lưu bằng CAS sau mỗi thao tác.

Health sẵn sàng sau 0.99 giây; Telegram polling kết nối. HTTPS công khai, đăng nhập admin và bảy tab đều đạt. 96 dòng tài khoản giữ nguyên digest trước/sau cutover; database và 12 container ứng dụng khác giữ nguyên ID, thời điểm khởi động, trạng thái và số restart. Không thay đổi cấu hình Nginx/Cloudflare. Có dump database và rollback sang bản Rust trước, chỉ tác động bot.

Trang mail thật sau triển khai trả thành công trong 1.620 ms rồi 487 ms; giữ 1 style block, 16 inline styles và 2 ảnh, iframe vẫn cách ly. Thư mẫu này không có OTP; chức năng Copy được kiểm tra riêng bằng fixture có mã. POST form admin với token giả trả 400, không echo secret, không thêm dòng; tổng tài khoản vẫn 96. Các bài Telegram gửi/xoá tin sử dụng Bot API loopback; không gửi tin thử tới người dùng Telegram thật.

Binary SHA-256: `9984bcba9f386e150e375880ab3cd1648636e05ccca3064fde31d444725e09fb`.

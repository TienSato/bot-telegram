# Telegram: lệnh, luồng thao tác và giới hạn

Bản Rust dùng Telegram Bot API qua HTTPS, long polling, một tiến trình cho nhiều bot. Supervisor đọc lại danh sách bot và cấu hình theo chu kỳ, chỉ khởi động lại bot bị thay đổi. Luồng lệnh, ghi chú, xuất tài khoản và trình bày kết quả đã được đối chiếu với source Python v1; xem [bảng đối chiếu](PARITY_V1.md).

| Lệnh/chức năng | Cách dùng |
| --- | --- |
| `/start`, `/help`, `/id`, `/features` | Giới thiệu, danh sách lệnh, Telegram ID và quyền của các tính năng trong database |
| `/them`, `/addmail` | Gửi tiếp nhiều dòng/file `.txt`, dữ liệu ngay sau lệnh, hoặc TXT với caption lệnh; bot kiểm tra hộp thư trước khi lưu |
| `/menu`, `/listmail` | Danh sách 15 tài khoản/trang, nút Trước/Sau và số trang; `/listmail` có email đầy đủ và tenant; ví dụ `/listmail 3` |
| `/mail <STT> [số mail]` | Bắt buộc số thứ tự tài khoản; mặc định 5 mail, tối đa 50 mail/lượt |
| `/code <STT> [số mail]` | Mã đầu tiên tìm thấy trong những mail mới nhất; mặc định kiểm tra 5 mail |
| `/codes <STT> [số mail]` | Các mã tìm thấy; mặc định kiểm tra 5 mail, tối đa 50 |
| `/maildetail <STT> <message ID>` | Chi tiết một mail, nội dung Telegram được rút gọn; webview dành cho bản HTML đầy đủ trong giới hạn tải |
| `/readall` | Đọc mail mới nhất của từng tài khoản ở nền; gửi kết quả dần theo thứ tự tài khoản |
| `/delmail <STT>` | Xoá ngay tài khoản như v1; nút xoá trong menu vẫn có xác nhận |
| `/cancel` | Huỷ bước nhập/ghi chú; yêu cầu dừng kiểm tra tài khoản và `/readall` của người dùng trong chat hiện tại |
| Nút tài khoản | Đọc mail, lấy code, tất cả code, xuất TK, ghi chú, xoá |
| Ghi chú | Gửi nội dung mới, `/xoa` để bỏ ghi chú; tối đa 2.000 ký tự; `/cancel` quay lại menu tài khoản |
| Nút xoá tất cả | Xác nhận trước khi xoá toàn bộ tài khoản của chính người dùng |

## Nhập và xuất tài khoản

Định dạng giữ nguyên:

```text
email|password|refresh_token|client_id
email|password|refresh_token|client_id|tenant_id
```

- Tối đa 2 MiB hoặc 10.000 dòng mỗi lượt; nhận file `.txt` hoặc MIME `text/*` như v1, giải mã UTF-8/BOM, UTF-16 có BOM và fallback Latin-1. Chuẩn hoá Unicode NFKC, bỏ ký tự điều khiển/vô hình đã biết; dùng cùng hàm với quản trị. Chữ đậm/nghiêng toán học, fullwidth và ligature tương thích được chuyển về dạng chuẩn; giữ chữ hoa/thường và dấu `!`, `*`, `$`. NFKC đã có trong parser Telegram trước bản cập nhật này. Trường tenant nhận GUID hoặc alias hợp lệ; dữ liệu phụ của nhà bán không tự trở thành tenant.
- **Mỗi dòng truy cập được hộp thư được thêm thành tài khoản riêng, kể cả email hoặc combo trùng.** Giữ hành vi thêm dòng trùng của v1; bổ sung kiểm tra truy cập trước khi ghi theo yêu cầu mới. Không tự gộp/xoá tài khoản trùng đang có. Chức năng cập nhật theo email trong quản trị là thao tác riêng.
- Đọc mail dùng OAuth refresh token; password không dùng để đăng nhập trong luồng này. **Dòng gốc sau chuẩn hoá vẫn được lưu để xuất lại, nên có chứa password nếu người dùng nhập password.** Database, backup và bản xuất có chứa thông tin bí mật.
- Trả số dòng đã kiểm tra/đã lưu/bị từ chối. Lỗi ghi đúng số dòng trong tin nhắn hoặc file gốc, tính cả vị trí dòng trống và dòng lệnh; chỉ hiển thị lý do an toàn cho 30 lỗi đầu, không lặp lại email, mật khẩu, token hay nguyên văn dòng lỗi.
- Tin nhập có dấu `|` sau chuẩn hoá được yêu cầu xoá; văn bản không có dấu hiệu combo được giữ lại để sửa. File được xoá sau khi tải thành công. File sai loại, quá lớn hoặc tải lỗi được giữ, cùng trạng thái chờ nhập để gửi lại mà không cần `/them` mới. Telegram có thể từ chối xoá nếu bot thiếu quyền.
- Nút **Xuất TK** gửi tài khoản về đúng chat nơi chủ sở hữu bấm nút, kể cả nhóm, như v1. Không yêu cầu mở chat riêng. Callback gắn với chủ sở hữu và kiểm tra lại quyền/tài khoản trong database trước khi xuất.
- Phiên nhập hoặc ghi chú hết hạn sau 30 phút. Hoàn tất/huỷ ghi chú dọn tin nhắn nhập và lời nhắc khi Telegram cho phép.

Đậm/nghiêng thông thường trong Telegram là entities tách khỏi nội dung; parser đọc nội dung thật và không cắt ký tự theo entities. Dấu Markdown gõ nguyên văn như `**` không tự bị xoá khỏi token/password. Các dấu trang trí kết hợp không thuộc quy tắc chuẩn hoá cũng không bị xoá tuỳ tiện; nếu dữ liệu không dùng được, bước truy cập hộp thư sẽ từ chối trước khi lưu.

Kiểm tra tài khoản gồm đổi token và thử truy cập hộp thư, không chỉ kiểm tra cú pháp hoặc token. Hộp thư rỗng được chấp nhận nếu truy cập thành công. Thông tin xác thực giống hệt nhau trong một lô chỉ được kiểm tra một lần; mỗi dòng gốc vẫn được lưu riêng, theo thứ tự, cùng refresh token mới nếu có. Kết quả kiểm tra này chỉ dùng trong lô đó, không phải cache trạng thái hợp lệ lâu dài.

Lô có cả dòng tốt/lỗi sẽ lưu dần từng dòng tốt. Lỗi thiếu quyền, token hết hạn, giới hạn yêu cầu, lỗi mạng và hết thời gian được phân biệt bằng thông báo an toàn. Với lỗi kết nối/timeout, dòng chưa được lưu và có thể nhập lại sau; không bị đánh dấu hỏng vĩnh viễn. Mỗi lần ghi kiểm tra lại người dùng/quyền; quyền bị thu hồi hoặc lỗi database làm dừng lô, giữ nguyên phần đã lưu.

Tải file, kiểm tra và ghi chạy trong công việc nền. Mỗi bot/chat/người dùng chỉ có một lượt nhập; toàn tiến trình tối đa bốn lượt. Trạng thái tải file, tiến độ và kết quả dùng lại cùng tin nhắn; tiến độ cập nhật khoảng hai giây một lần và khi kết thúc. `/menu`, đọc mail khác và `/cancel` vẫn dùng được. Huỷ ngừng các lượt chưa kiểm tra, lưu kết quả đã xác minh xong đang chờ; không thêm dòng thất bại hoặc chưa xác minh. Công việc không phục hồi sau khi tiến trình khởi động lại; các dòng đã ghi vẫn ở database.

## Luồng hiển thị như v1

Menu tài khoản, phân trang và xác nhận xoá sửa tin nhắn menu hiện có. Các nút đọc mail/lấy mã thay menu cũ bằng kết quả và có nút quay lại. Tin lệnh gửi cho bot được dọn cả khi bị từ chối quyền hoặc gặp lỗi xử lý; không xoá lệnh chỉ rõ bot khác. Ghi chú xoá tin nhập và mọi phần của lời nhắc trước khi trả kết quả, kèm xác nhận đã lưu/đã xoá.

Chỉ phản hồi thông tin `/start`, `/help`, `/id`, `/features` trong nhóm có lịch tự xoá sau 60 giây như v1, kể cả khi bị chia thành nhiều tin. Phản hồi riêng và kết quả đọc mail/nhập tài khoản không có TTL tự xoá chung; việc thay/xoá menu theo nút là một luồng riêng.

Kết quả giữ tiêu đề, người gửi, ngữ cảnh mã và mã có thể sao chép. Bot dùng Telegram entities để thể hiện chữ đậm, code và liên kết; nội dung mail được xử lý như văn bản, không chèn thẳng HTML vào định dạng Telegram. Tin dài tự chia ở 3.500 đơn vị UTF-16, không cắt hỏng emoji hoặc định dạng. Bàn phím chỉ nằm ở phần cuối; khi sửa tin nhiều phần, bàn phím cũ ở phần đầu được xoá để tránh nút cũ còn hoạt động.

Đọc mail bắt đầu ngay khi công việc được nhận, không chờ HTTP trả lời callback hoặc tin “Đang đọc…”. Nếu sau 300 ms vẫn chưa xong, bot gửi trạng thái đồng thời với việc đọc; kết quả sửa chính tin trạng thái đó. Lượt nhanh bỏ qua trạng thái. Bot chờ biết ID tin trạng thái trước khi gửi kết quả, tránh trạng thái xuất hiện sau kết quả.

Chi tiết HTML chuyển thành văn bản dễ đọc trong Telegram, giữ nhãn và đích HTTP(S) của liên kết đăng nhập/xác nhận. Tối đa tám liên kết khác nhau được đưa thành nút; HTTPS trong chat riêng dùng web app, nhóm dùng URL thông thường. Trang xem thư giữ CSS, ảnh và cấu trúc HTML đã lọc trong iframe sandbox, có nút sao chép và gọi Telegram WebApp `ready`/`expand`.

## Tốc độ và giới hạn

Danh sách tài khoản chỉ đọc `id/email/note/tenant_id` của một trang. Bấm tài khoản truy vấn trực tiếp bằng `user_id` và `id`, không tải toàn bộ refresh token. Lệnh theo STT lấy một hàng từ database.

Các cập nhật trong một chat được xếp thứ tự để tránh đua trạng thái nhập. Đọc mail chạy thành công việc riêng, nên `/readall` không giữ hàng đợi tương tác của chat. Mỗi bot có tối đa 16 yêu cầu đọc tương tác đang chạy; khi đủ sẽ báo bận.

Toàn tiến trình có tối đa hai công việc `/readall`; mỗi công việc chuẩn bị tối đa hai lượt đọc đồng thời và giữ thứ tự đầu ra. Một semaphore dùng chung giới hạn **tổng I/O của `/readall` và kiểm tra nhập tài khoản ở hai lượt**, không nhân lên theo số công việc. Giới hạn chung của mail service vẫn áp dụng; mức worker tối thiểu là bốn để công việc nền không chiếm hết slot đọc tương tác.

`/cancel` dừng lập lịch lượt tiếp theo, huỷ lượt đọc đang chờ/đang chạy và chờ lưu refresh token đã xoay vòng trước khi hoàn tất. Kết quả chưa gửi có thể bị bỏ khi huỷ. Có thể dùng `/menu`, `/mail` hoặc nút khác trong lúc bulk đang chạy. Khi bot dừng hoặc khởi động lại do cấu hình đổi, các công việc và trạng thái RAM của bot cũng bị huỷ.

IMAP tái sử dụng phiên đã xác thực: tối đa 32 phiên nhàn rỗi, hết hạn sau 90 giây. Mỗi lần đọc vẫn `EXAMINE` và `FETCH` dữ liệu hiện tại; đây không phải cache kết quả hộp thư. Kết nối hỏng bị loại và được mở lại có giới hạn. Token cache, khoá theo tài khoản, timeout và lưu refresh token kiểu compare-and-swap vẫn được áp dụng.

Nút “Xem thêm” truy vấn đúng trang kế tiếp, chỉ lấy thêm một thư để biết có trang sau; không tải lại toàn bộ phần đầu hộp thư. Mỗi trang nút có 10 thư, tiếp tục đến khi hết thư; đã bỏ giới hạn 1.000 vị trí của bản Rust trước. Phép tính vị trí được kiểm tra tràn số; giới hạn của nhà cung cấp vẫn áp dụng. `MAX_MAIL_WORKERS` và `TOKEN_EXCHANGE_CONCURRENCY` đọc lại từ database mỗi 30 giây; khi giảm, tác vụ đang chạy được hoàn tất trước khi giới hạn mới có đủ slot.

Log đo thời gian đọc và xử lý đến khi gửi kết quả chỉ chứa ID tài khoản, loại thao tác, số mili giây và trạng thái thành công; không chứa token hoặc nội dung thư. Số đo backend thực tế nhỏ được ghi ở [README](../README.md); không coi đó là độ trễ Telegram đầu cuối.

## Phạm vi tương thích và vận hành

- Menu 15 tài khoản/trang thay cho bàn phím chứa toàn bộ tài khoản. Nút mới gắn ID tài khoản và chủ sở hữu; nút Python cũ không được chuyển đổi. Gửi `/menu` để tạo lại.
- `PUBLIC_BASE_URL` không rỗng trong database được ưu tiên, biến môi trường là dự phòng. Khi có URL HTTPS, danh sách thư từ nút đọc có nút webview trong chat riêng và liên kết URL trong nhóm.
- Nếu chưa có URL, danh sách từ nút đọc vẫn mở được chi tiết trong Telegram. Nút hết hạn sau 15 phút hoặc khi bot khởi động lại; bấm “Đọc lại” để tạo mới. Cache tối đa 4.096 mục/bot nên nút cũ có thể hết hạn sớm khi nhiều thư mới được thêm.
- Chỉ một consumer long polling chạy trên một token. Dừng bản Python trước khi chạy Rust. Nếu trước đó dùng webhook, cần xoá webhook trước khi chạy long polling; Rust không tự thay webhook.
- Công việc và trạng thái nhập chỉ ở RAM, không phục hồi sau restart. Long polling không phải hàng đợi tác vụ bền vững và không bảo đảm chống xử lý lặp qua mọi sự cố.
- Giới hạn tải body/response vẫn áp dụng; chưa có chức năng tải file đính kèm. HTML được lọc để chặn mã thực thi và form, nên một số email phức tạp có thể hiển thị khác ứng dụng mail.

Kiểm thử cục bộ bao gồm nhập Unicode/số dòng gốc, lô xác minh tốt/lỗi, chia sẻ probe cho dòng trùng, giữ thứ tự/raw input/token mới, huỷ trước khi chạy và lưu kết quả đã xác minh khi huỷ. Bot API HTTP giả lập kiểm tra payload/thứ tự xoá lệnh và mọi phần lời nhắc, mốc TTL nhóm 60 giây, giữ phản hồi riêng, tải file trước khi xoá, giữ file/FSM khi lỗi, phân trang 10.000 tài khoản, chia tin/bàn phím cuối và không gửi bản sao khi Telegram trả 429. Các test khác kiểm tra callback/chủ sở hữu, entities UTF-16, cache TTL, xuất đúng nhóm, giới hạn/thứ tự bulk và đọc đồng thời với trạng thái. Không gửi tin Telegram thật trong các test này. Kết quả mới nhất nằm tại [KIEM_THU.md](KIEM_THU.md).

Tài liệu API tham chiếu: [Telegram Bot API](https://core.telegram.org/bots/api), đặc biệt `getUpdates`, `sendMessage`, `editMessageText`, `answerCallbackQuery`, `getFile` và `deleteMessage`.

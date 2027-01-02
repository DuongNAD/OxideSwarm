# OxideSwarm First-Use Study — Participant Guide (EN / VI)

> One-page plain goal sheet for participants (`ADOPT-1` round one). Read before starting. You can stop at any step. This sheet gives your goals and safety boundaries only — use the public documentation to find the commands, and tell the facilitator whenever something is unclear before asking for a hint.

---

## English

### Your goal (about 15 to 30 minutes)
1. **Install OxideSwarm** on your computer using only the public [README](../../../README.md#install) (or the USB folder if the facilitator hands you one). Tell the facilitator aloud whenever something is unclear before asking for help.
2. **Join the temporary study cluster** using the one-time invite from the facilitator, confirm the 6-digit pairing check, and connect your machine as an isolated worker.
3. **Verify a small change on the target system:** run a first check on the target machine and read the returned result to confirm the job ran there.
4. **Collect a result file (and optionally try one job of your own):** send a tiny dummy input file, retrieve the output file back to your machine, and — if you named a slow computer job earlier — try running a small version of it.
5. **Stop the worker cleanly** (`Ctrl+C`) and confirm that everything has stopped.

### How your machine stays protected
- This study uses a **dedicated temporary cluster** and a **fresh folder for each round**, completely separate from any personal profile, real project files, or existing OxideSwarm installation. On Windows, keep the temporary study folder on an NTFS drive such as `C:`, not an exFAT USB drive.
- Tasks run with filesystem isolation enabled (where supported by your OS), restricting file writes to the task's own temporary sandbox and blocking reads of your home folder and SSH keys.
- You stay in control: only your terminal starts the worker, and pressing `Ctrl+C` ends running tasks immediately.
- Provenance check note: if the GitHub CLI (`gh`) is not installed or not signed in on your machine, the installer verifies the `SHA256SUMS` digest only and skips build-provenance attestation. Only treat build provenance as verified when the attestation command actually runs and succeeds.

### What is recorded (and what is never collected)
- **Recorded (under an anonymous round label `P1`..`P5`):** your OS and architecture, the release version reported by the installed binary, how long each step took, where you paused or asked for help, what kind of job you tried, and (once, 14 days later) whether you used OxideSwarm again.
- **Never collected or stored in records:** your real name, username, computer hostname, IP address, passwords, invite codes, pairing codes, cluster secrets or node keys, contents of your files, screen recordings, or background usage telemetry. OxideSwarm has no telemetry; across networks (P2P mode), encrypted traffic between the machines may pass through a public relay (n0/iroh), which sees addresses and amounts, not content.

### How to stop or remove everything
- Press `Ctrl+C` in the worker terminal at any time to disconnect and terminate any running task on your machine.
- Tell the facilitator you want to stop; no reason is needed.
- To clean up afterwards, delete only the study binaries you installed and the fresh temporary folder created for this round (never delete an existing personal configuration folder or real project files). On Windows, if filesystem isolation was used, run the ACL cleanup script from the USB kit or ask the facilitator for the repository's Windows ACL revocation script before deleting the temporary folder. Ask the facilitator to revoke your temporary study key on the study master.

---

## Tiếng Việt

### Mục tiêu của bạn (khoảng 15 đến 30 phút)
1. **Cài đặt OxideSwarm** trên máy của bạn chỉ từ phần hướng dẫn công khai [README](../../../README.md#install) (hoặc từ thư mục USB nếu người điều phối đưa cho bạn). Nếu thấy chỗ nào khó hiểu, hãy nói ra trước khi nhờ gợi ý.
2. **Tham gia cụm thử nghiệm tạm thời** bằng lời mời dùng một lần từ người điều phối, đối chiếu mã ghép nối 6 chữ số, và kết nối máy của bạn làm một worker có cô lập.
3. **Kiểm tra một thay đổi nhỏ trên hệ đích:** chạy lượt kiểm tra đầu tiên trên máy đích và đọc kết quả trả về để xác nhận tác vụ đã chạy đúng máy.
4. **Lấy tệp kết quả (và không bắt buộc: thử một công việc của chính bạn):** gửi một tệp thử nhỏ đi, nhận lại tệp kết quả về máy, và — nếu trước đó bạn có nêu một việc hay phải chờ trên máy — thử chạy một phiên bản nhỏ của việc đó.
5. **Dừng worker an toàn** (`Ctrl+C`) và xác nhận mọi tiến trình đã dừng hết.

### Máy tính của bạn được bảo vệ thế nào
- Buổi thử nghiệm dùng một **cụm tạm thời riêng** và một **thư mục mới riêng cho từng vòng**, hoàn toàn tách biệt với hồ sơ cá nhân, tệp dự án thật hoặc bản OxideSwarm cài sẵn. Trên Windows, hãy đặt thư mục thử nghiệm tạm trên ổ đĩa NTFS như `C:`, không đặt trên USB định dạng exFAT.
- Tác vụ chạy ở chế độ cô lập hệ thống tệp (khi hệ điều hành hỗ trợ), chỉ được ghi vào thư mục tạm của chính tác vụ đó và bị chặn đọc thư mục cá nhân hay khóa SSH của bạn.
- Bạn toàn quyền dừng bất cứ lúc nào: chỉ bạn mới bật worker trên máy mình, và nhấn `Ctrl+C` sẽ dừng ngay các tác vụ đang chạy.
- Lưu ý kiểm tra nguồn gốc bản dựng: nếu máy bạn chưa cài hoặc chưa đăng nhập GitHub CLI (`gh`), trình cài đặt chỉ kiểm tra hàm băm `SHA256SUMS` và bỏ qua bước xác thực nguồn gốc bản dựng. Chỉ coi là đã kiểm nguồn gốc khi lệnh xác thực thực sự chạy thành công.

### Những gì được ghi nhận (và những gì tuyệt đối không thu thập)
- **Được ghi nhận (chỉ gắn nhãn ẩn danh theo vòng `P1`..`P5`):** hệ điều hành và kiến trúc CPU, phiên bản thực tế do tệp thực thi báo ra, thời gian hoàn thành từng bước, chỗ nào bạn dừng lại hoặc cần gợi ý, loại công việc bạn đã thử, và (một lần duy nhất sau 14 ngày) bạn có tự dùng lại OxideSwarm hay không.
- **Tuyệt đối không thu thập hay lưu lại:** tên thật, tên tài khoản máy, tên máy, địa chỉ IP, mật khẩu, chuỗi mời, mã ghép nối, khóa bí mật cụm hay khóa máy, nội dung tệp của bạn, video quay màn hình, hay telemetry ngầm. OxideSwarm không thu thập telemetry; khi kết nối khác mạng (chế độ P2P), lưu lượng đã mã hóa giữa các máy có thể đi qua relay công cộng (n0/iroh), máy chủ này chỉ thấy địa chỉ và dung lượng, không thấy nội dung.

### Cách dừng hoặc xóa sạch sau khi thử nghiệm
- Nhấn `Ctrl+C` trong cửa sổ terminal đang chạy worker bất cứ lúc nào để ngắt kết nối và dừng mọi tác vụ đang chạy trên máy.
- Báo cho người điều phối nếu bạn muốn dừng giữa chừng; không cần giải thích lý do.
- Để dọn sạch sau buổi thử nghiệm, chỉ xóa các tệp thực thi đã cài cho buổi thử và thư mục tạm mới tạo riêng cho vòng này (không bao giờ xóa thư mục cấu hình cá nhân có sẵn hay tệp dự án thật). Trên Windows, nếu có dùng chế độ cô lập hệ thống tệp, hãy chạy kịch bản thu hồi quyền ACL từ thư mục USB kit hoặc xin người điều phối bản sao kịch bản thu hồi ACL của kho mã nguồn trước khi xóa thư mục tạm. Đồng thời nhắc người điều phối thu hồi khóa tạm của máy bạn trên máy master thử nghiệm.

# Wakeframe OS

Wakeframe 是為微控制器上的自主 agent 設計的事件驅動作業系統。第一個板級目標是 **BBC micro:bit v1（nRF51822 / Cortex‑M0）**。從 reset vector 到 agent、Flash、LED 與 UART 都在同一份裸機 ARM 韌體裡。核心使用 `no_std`，記憶體在編譯期配置。

參考應用是一塊可離線工作的接點警報板。乾接點觸發時，警報 agent 鎖存狀態並點亮 LED。接點放開後燈維持亮起，直到收到清除事件。另一個 agent 每秒透過 UART 發出遞增的健康計數。重新開機時，警報會恢復，健康計數從頭開始。

## 建置與執行

從 repo 根目錄執行下列指令。開發環境需要近期的 stable Rust、QEMU 的 `qemu-system-arm`，以及 Python 3。

```sh
rustup target add thumbv6m-none-eabi
cargo test --locked
cargo firmware
python3 scripts/test-board.py --trace target/board.trace
```

`cargo firmware` 會產生 `target/thumbv6m-none-eabi/release/wakeframe-microbit`。板級測試會啟動這個 ELF、拉低模擬接點、讀取 GPIO 輸出暫存器、重設 MCU，再從 UART 清除已恢復的警報。可用 `QEMU=/path/to/qemu-system-arm` 指定模擬器。QEMU 的 microbit 機型實作了本板所用的 GPIO、UART、硬體計時器與 NVMC。[QEMU 機型文件](https://www.qemu.org/docs/master/system/arm/nrf.html)

也可以互動執行。於終端輸入 `!` 觸發、`c` 清除，`Ctrl-A X` 離開。

```sh
qemu-system-arm -M microbit -nographic \
  -kernel target/thumbv6m-none-eabi/release/wakeframe-microbit
```

## 燒錄與接線

用 GNU objcopy 或 llvm-objcopy 將 ELF 轉成 Intel HEX，接上 **v1** 板，把產物複製至該板的 `MICROBIT` USB 磁碟，待燒錄完成再連線。編譯時已將最後兩頁 Flash 保留給 journal。重刷或整片擦除可能清除先前存下的警報。

```sh
objcopy -O ihex target/thumbv6m-none-eabi/release/wakeframe-microbit target/wakeframe-v1.hex
```

| 介面 | 操作 |
| --- | --- |
| 邊緣接腳 P1 與 GND | 接一個常開乾接點。閉合觸發警報，P1 使用內部上拉。 |
| 板上按鈕 A / B | A 觸發，B 清除。接點與按鈕約每 20 ms 取樣，兩次一致後認定狀態改變。 |
| LED 矩陣 | row 1 / column 1 的單一像素代表鎖存狀態。 |
| USB 序列埠 | 115200、8N1。送出 `!` 或 `c`，接收開機、事件、輸出、溢位與 agent 故障紀錄。 |

板級設定使用 v1 的接腳配置。[micro:bit 接腳文件](https://tech.microbit.org/hardware/edge-connector/) · [v1 板級腳位表](https://tinygo.org/docs/reference/microcontrollers/machine/microbit/)

## 架構與執行契約

```text
GPIO ── TIMER0 取樣 ──┐
                      ├─ 固定容量事件佇列 ── 依 topic 分派 ── agent 執行器
UART ── RX 中斷 ──────┘                                        │
                                              檢查輸出權限、提交新狀態
                                                              │
                                                    NVMC / GPIO / UART
```

| 元件 | 責任 |
| --- | --- |
| `kernel/` | 事件、固定大小 FIFO、有指令預算的直譯器，以及可測試的雙頁 Flash journal。核心可在 MCU 和開發主機編譯。 |
| `apps/alarm-panel/` | agent 指令、topic 訂閱、安裝權限與指令預算。桌面重播使用同一份程式與安裝設定。 |
| `boards/microbit-v1/` | 記憶體配置、啟動入口、中斷、閒置睡眠、Flash 寫入、LED 與 UART。這裡決定實體輸入如何轉成事件，以及輸出埠對應哪一個周邊。 |
| `legacy/` | 先前的 Linux/userspace 原型，有自己的 Cargo workspace 與使用說明。 |

**排程。** 中斷將帶有 topic 與數值的事件送入 16 格 FIFO。前景逐一叫用訂閱該事件的 agent；佇列滿時捨棄新事件並記錄累積數。空佇列檢查與 `WFI` 位於同一個遮罩中斷的區段，從而避免檢查後錯過喚醒。這個板級版本保留 50 Hz 的取樣時鐘。

**執行與故障隔離。** 每個 agent 有兩個私有 32 位元狀態字、暫時累加器和經檢查的跳躍目標。安裝端授予一個輸出埠及每事件的指令數上限。指令集只能操作輸入值、私有狀態、流程與輸出請求。非法跳躍、預算耗盡或越權輸出會丟棄該步驟，停用這個 agent 至下次開機。其餘 agent 繼續執行。信任邊界是直譯指令集；驅動、核心和一起連結的原生程式碼屬於可信任韌體。

**復原。** 每個步驟先在狀態副本上執行，結束時檢查權限。警報狀態改變後，核心要求裝置提交 checkpoint，成功後才更新 RAM 並驅動輸出。板上 journal 專供警報 agent 使用。它在兩個 1 KiB 頁面追加定長紀錄，每筆包含版本、序號、狀態與 CRC32，最後才寫入提交標記。換頁時保留含最新有效紀錄的一頁。開機選回最新有效狀態後重新設定 LED，兩次設定相同電位的效果相同。健康計數與尚未處理的 FIFO 事件存在 RAM 中。

**重播。** UART 的 `restore` 行記錄每次開機的狀態，`event` 行記錄實際分派順序。以下指令可重播一段完整擷取，並比較 agent 輸出。重播範圍是成功執行的 agent 決策；實體取樣時序、Flash 故障與耗電須另行量測。

```sh
cargo run --quiet --locked -p wakeframe-alarm-panel --example replay \
  < target/board.trace > target/replayed.txt
grep -E '^(alarm|health)=' target/board.trace | diff - target/replayed.txt
```

## 驗證範圍與下一個硬體里程碑

主機測試覆蓋佇列滿載、指令失控、越權、提交失敗、CRC 損壞，以及在追加紀錄和換頁擦除過程中逐字中止後復原。板級測試以 QEMU 執行發佈用 ARM ELF。這版的 agent 隨韌體靜態安裝，第一個實體板里程碑是量測峰值 stack、閒置電流、事件到 LED 的最壞延遲，再以實際斷電驗證 NVMC 的復原行為。後續板級設計可用 RTC 與接腳變化喚醒替代週期取樣。

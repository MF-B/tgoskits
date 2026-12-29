// One process hosts one or more nodes. Only ROS topics inside a per-run namespace
// are used. No node opens a device or publishes actuator commands.
#include "frame.hpp"

#include <rclcpp/rclcpp.hpp>
#include <std_msgs/msg/u_int8_multi_array.hpp>
#include <atomic>
#include <cmath>
#include <ctime>
#include <csignal>
#include <cstdlib>
#include <iostream>
#include <sstream>
#include <unistd.h>
#include <sys/utsname.h>

namespace {
using Frame = std_msgs::msg::UInt8MultiArray;
using namespace std::chrono_literals;
using namespace bench;

volatile std::sig_atomic_t stopping = 0;
void terminate_run(int) { stopping = 1; }

uint64_t now_ns() {
    timespec t{};
    if (clock_gettime(CLOCK_MONOTONIC, &t)) throw std::runtime_error("CLOCK_MONOTONIC");
    return t.tv_sec * 1000000000ULL + t.tv_nsec;
}

// StarryOS reports release 10.0.0.  best_effort warmup is always limited to
// real Linux kernels (`--warmup on` asks for it explicitly there; StarryOS is
// never warmed).  Fast exit is opt-in and only honoured on StarryOS.
constexpr const char *kStarryRelease = "10.0.0";

bool starry_kernel() {
    utsname u{};
    return uname(&u) == 0 && std::string(u.release) == kStarryRelease;
}

bool env_flag(const char *name) {
    const char *value = std::getenv(name);
    if (!value || !*value) return false;
    const std::string text(value);
    if (text == "1" || text == "true") return true;
    if (text == "0" || text == "false") return false;
    throw std::invalid_argument(std::string("invalid boolean in ") + name + ": " + text);
}

std::string warmup_mode() {
    const char *value = std::getenv("ROBOT_BENCH_WARMUP");
    if (!value || !*value) return "auto";
    const std::string mode(value);
    if (mode != "auto" && mode != "on" && mode != "off")
        throw std::invalid_argument("ROBOT_BENCH_WARMUP must be auto, on or off");
    return mode;
}

bool warmup_enabled(bool best_effort, const std::string &mode) {
    return best_effort && mode != "off" && !starry_kernel();
}

bool starry_fast_exit() {
    return starry_kernel() && env_flag("ROBOT_BENCH_STARRY_FAST_EXIT");
}

struct Window {
    std::atomic<uint64_t> start{0}, end{0};
    bool running(uint64_t now) const {
        const auto begin = start.load();
        return begin && now >= begin && now < end && !stopping;
    }
};

struct Input {
    std::string name;
    uint64_t stream, value = 0;
    uint64_t warm_received = 0;
    size_t size;
    Stats stats;
    rclcpp::Subscription<Frame>::SharedPtr subscription;
};

// Spec from the launcher: name:payload_bytes:source_hz:reader_count[:input=bytes]...
// A source has a timer, a relay waits for all its inputs, a sink only validates.
class Stage : public rclcpp::Node {
    Window &window_;
    const uint64_t generation_;
    bool warmup_;
    bool warmed_ = false;
    uint64_t warm_ns_ = 0;
    uint64_t stream_, first_tx_ = 0, last_tx_ = 0;
    size_t readers_;
    Frame message_;
    Frame warm_message_;
    std::vector<std::unique_ptr<Input>> inputs_;
    rclcpp::Publisher<Frame>::SharedPtr pub_;
    rclcpp::TimerBase::SharedPtr timer_;

    void send(uint64_t value) {
        const uint64_t now = now_ns();
        if (!window_.running(now)) return;
        const Header header{stream_, generation_, sent + 1, now, value};
        fill(message_.data, header);
        pub_->publish(message_);
        if (!sent) first_tx_ = now;
        last_tx_ = now;
        ++sent;
    }

    void receive(Input &edge, const Frame &msg) {
        const auto now = now_ns();
        // Warmup frames carry seq=0 and are never measured.
        if (msg.data.size() >= sizeof(Header)) {
            Header raw{};
            std::memcpy(&raw, msg.data.data(), sizeof(raw));
            if (!raw.seq) {
                if (raw.stream == edge.stream) ++edge.warm_received;
                return;
            }
        }
        Header h{};
        if (!valid(msg.data, edge.size, edge.stream, now, h)) {
            ++edge.stats.bad;
            return;
        }
        if (!edge.stats.accept(h, now)) return;
        ++received;
        edge.value = pattern(h);
        // The first input drives the output, using the latest observation on
        // the remaining inputs. All callbacks of a stage are mutually exclusive.
        if (!pub_ || inputs_.front().get() != &edge) return;
        uint64_t mixed = 0;
        for (const auto &in : inputs_) {
            if (!in->stats.count) return;
            mixed = (mixed << 1) ^ in->value;
        }
        send(mixed);
    }

public:
    std::atomic<uint64_t> sent{0}, received{0};

    Stage(const std::string &spec, const std::string &ns, const rclcpp::QoS &qos,
          Window &window, uint64_t generation, bool warmup)
        : Node(spec.substr(0, spec.find(':')), ns,
               rclcpp::NodeOptions().enable_rosout(false).start_parameter_services(false)
                   .start_parameter_event_publisher(false).use_intra_process_comms(false)),
          window_(window), generation_(generation), warmup_(warmup) {
        std::istringstream fields(spec);
        auto next = [&fields]() {
            std::string field;
            if (!std::getline(fields, field, ':')) throw std::invalid_argument("stage spec");
            return field;
        };
        const auto topic = next();
        stream_ = stream_id(ns + '/' + topic);
        const size_t size = std::stoul(next());
        const auto rate = std::stod(next());
        readers_ = std::stoul(next());
        if (size) {
            if (size < 64 || size > (4U << 20)) throw std::invalid_argument("frame size");
            pub_ = create_publisher<Frame>(topic, qos);
            message_.data.resize(size);
            warm_message_.data.resize(size);
        }
        for (std::string field; std::getline(fields, field, ':');) {
            auto input = std::make_unique<Input>();
            const auto split = field.find('=');
            input->name = field.substr(0, split);
            input->stream = stream_id(ns + '/' + input->name);
            input->size = std::stoul(field.substr(split + 1));
            input->subscription = create_subscription<Frame>(input->name, qos,
                [this, edge = input.get()](Frame::ConstSharedPtr msg) { receive(*edge, *msg); });
            inputs_.push_back(std::move(input));
        }
        if (rate > 0) {
            if (!pub_ || !inputs_.empty() || rate > 1000) throw std::invalid_argument("source spec");
            timer_ = create_wall_timer(std::chrono::nanoseconds(std::llround(1e9 / rate)),
                                       [this]() { send(0); });
        }
    }

    std::string pending() const {
        std::ostringstream out;
        if (pub_) {
            const auto actual = pub_->get_subscription_count();
            if (actual < readers_) out << get_name() << '=' << actual << '/' << readers_ << ' ';
        }
        for (const auto &in : inputs_) {
            if (!in->subscription->get_publisher_count()) out << in->name << "->" << get_name() << ' ';
        }
        return out.str();
    }

    // Absorb the first-write race on freshly matched best_effort endpoints.
    // Called once after discovery is complete and before the supervisor's
    // window start, so seq=0 is never inside the measured window and never
    // touches sent/first_ns/last_ns.  Relays warm their own publisher edges too.
    void warm() {
        if (!pub_ || !warmup_ || warmed_) return;
        const auto now = now_ns();
        fill(warm_message_.data, Header{stream_, generation_, 0, now, 0});
        pub_->publish(warm_message_);
        warm_ns_ = now;
        warmed_ = true;
    }

    void finish(std::ostream &out) const {
        out << "{\"name\":\"" << get_name() << "\",\"sent\":" << sent
            << ",\"warm_sent\":" << (warmed_ ? 1 : 0) << ",\"warm_ns\":" << warm_ns_
            << ",\"first_ns\":" << first_tx_ << ",\"last_ns\":" << last_tx_ << ",\"inputs\":{";
        bool first = true;
        for (const auto &edge : inputs_) {
            if (!first) out << ',';
            out << '"' << edge->name << "\":";
            edge->stats.report(out);
            first = false;
        }
        out << "},\"warm_received\":{";
        first = true;
        for (const auto &edge : inputs_) {
            if (!first) out << ',';
            out << '"' << edge->name << "\":" << edge->warm_received;
            first = false;
        }
        out << "}}";
    }
};

int run(int argc, char **argv) {
    if (argc < 7) throw std::invalid_argument("use the robot-bench launcher");
    const auto generation = std::stoull(argv[2]);
    auto qos = rclcpp::QoS(std::stoul(argv[4])).durability_volatile();
    const bool best_effort = std::string(argv[3]) == "best_effort";
    const bool warmup = warmup_enabled(best_effort, warmup_mode());
    if (best_effort) qos.best_effort();
    else qos.reliable();
    std::unique_ptr<rclcpp::Executor> executor;
    if (std::string(argv[5]) == "multi") {
        executor = std::make_unique<rclcpp::executors::MultiThreadedExecutor>(
            rclcpp::ExecutorOptions(), 2);
    } else {
        executor = std::make_unique<rclcpp::executors::SingleThreadedExecutor>();
    }
    Window window;
    std::vector<std::shared_ptr<Stage>> stages;
    for (int i = 6; i < argc; ++i) {
        auto stage = std::make_shared<Stage>(argv[i], argv[1], qos, window, generation, warmup);
        executor->add_node(stage);
        stages.push_back(stage);
    }
    uint64_t last_tick = 0, last_report = 0;
    auto control = stages.front()->create_wall_timer(50ms, [&]() {
        if (stopping) {
            executor->cancel();
            return;
        }
        if (!window.start) {
            std::string missing;
            for (const auto &stage : stages) missing += stage->pending();
            if (!missing.empty()) {
                const auto now = now_ns();
                if (now - last_report >= 2000000000) {
                    std::cout << "WAIT " << missing << std::endl;
                    last_report = now;
                }
                return;
            }
            // Discovery is complete. Warm every publisher (sources and relays)
            // once from a separate buffer before announcing readiness; the
            // supervisor still adds its start lead time, so seq=0 is sent and
            // consumed before window.start and never updates measured counters.
            for (const auto &stage : stages) stage->warm();
            std::cout << "RB {\"event\":\"ready\",\"ns\":" << now_ns() << '}' << std::endl;
            // The supervisor releases all workers against one CLOCK_MONOTONIC window.
            uint64_t begin, end;
            if (!(std::cin >> begin >> end) || begin >= end) {
                executor->cancel();
                return;
            }
            window.end = end;
            window.start = begin;
        }
        const auto now = now_ns();
        if (now - last_tick < 250000000) return;
        last_tick = now;
        std::ostringstream line;
        line << "RB {\"event\":\"tick\",\"ns\":" << now << ",\"counts\":[";
        for (const auto &s : stages) {
            if (s != stages.front()) line << ',';
            line << '[' << s->sent << ',' << s->received << ']';
        }
        std::cout << line.str() << "]}" << std::endl;
    });
    executor->spin();
    if (!window.start) return 2;
    std::cout << "RB {\"event\":\"end\",\"ns\":" << now_ns()
              << ",\"warmup\":" << (warmup ? "true" : "false") << ",\"nodes\":[";
    for (const auto &s : stages) {
        if (s != stages.front()) std::cout << ',';
        s->finish(std::cout);
    }
    std::cout << "]}" << std::endl;
    std::cout.flush();
    std::cerr.flush();
    // Fast exit (StarryOS + explicit --starry-fast-exit only) must happen
    // before run()'s locals are destroyed: executor/stage teardown is what can
    // block with 20 participants.  Normal runs fall through to graceful
    // destruction and rclcpp::shutdown() in main.
    if (starry_fast_exit()) ::_exit(0);
    return 0;
}
} // namespace

int main(int argc, char **argv) {
    try {
        std::signal(SIGINT, terminate_run);
        std::signal(SIGTERM, terminate_run);
        rclcpp::init(1, argv, rclcpp::InitOptions(), rclcpp::SignalHandlerOptions::None);
        const int status = run(argc, argv);
        // StarryOS fast exit is opt-in (20-participant stress).  status != 0
        // means no measurement window was produced; still skip teardown only
        // when explicitly requested.  Linux always takes the graceful path.
        if (starry_fast_exit()) {
            std::cout.flush();
            std::cerr.flush();
            ::_exit(status);
        }
        rclcpp::shutdown();
        return status;
    } catch (const std::exception &e) {
        std::cerr << "worker failed: " << e.what() << std::endl;
        return 1;
    }
}

#include <cstdio>
#include <cstdlib>
#include <cstring>
#include <memory>
#include <string>
#include <vector>

#include "zigros_examples/publisher.hpp"
#include "zigros_examples/service.hpp"
#include "zigros_examples/subscription.hpp"

namespace
{

// Everything the app can be told to do on the command line. rcl_init rejects
// unknown flags, so all of these are pulled out of argv before rclcpp::init.
struct Cli
{
  std::string role = "all";
  std::string reliability = "reliable";
  std::string durability = "volatile";
  int depth = 1;
  bool keep_all = false;
  int deadline_ms = 0;
  int period_ms = 1000;
  bool report_qos_events = false;
};

// Matches both "--flag value" and "--flag=value".
bool take_value(int argc, char * argv[], int & i, const char * name, std::string & out)
{
  std::string a = argv[i];
  std::string key = name;
  if (a == key) {
    if (i + 1 >= argc) {
      fprintf(stderr, "error: %s requires a value\n", name);
      exit(2);
    }
    out = argv[++i];
    return true;
  }
  if (a.compare(0, key.size() + 1, key + "=") == 0) {
    out = a.substr(key.size() + 1);
    return true;
  }
  return false;
}

Cli parse_args(int argc, char * argv[], std::vector<char *> & passthrough)
{
  Cli cli;
  std::string v;
  for (int i = 0; i < argc; ++i) {
    std::string a = argv[i];
    if (take_value(argc, argv, i, "--role", v)) {
      cli.role = v;
      continue;
    }
    if (take_value(argc, argv, i, "--reliability", v)) {
      cli.reliability = v;
      continue;
    }
    if (take_value(argc, argv, i, "--durability", v)) {
      cli.durability = v;
      continue;
    }
    if (take_value(argc, argv, i, "--depth", v)) {
      cli.depth = atoi(v.c_str());
      continue;
    }
    if (take_value(argc, argv, i, "--deadline-ms", v)) {
      cli.deadline_ms = atoi(v.c_str());
      continue;
    }
    if (take_value(argc, argv, i, "--period-ms", v)) {
      cli.period_ms = atoi(v.c_str());
      continue;
    }
    if (a == "--keep-all") {
      cli.keep_all = true;
      continue;
    }
    if (a == "--qos-events") {
      cli.report_qos_events = true;
      continue;
    }
    passthrough.push_back(argv[i]);
  }
  return cli;
}

rclcpp::QoS make_qos(const Cli & cli)
{
  rclcpp::QoS qos =
    cli.keep_all ? rclcpp::QoS(rclcpp::KeepAll()) : rclcpp::QoS(rclcpp::KeepLast(cli.depth));
  if (cli.reliability == "best_effort") {
    qos.best_effort();
  } else {
    qos.reliable();
  }
  if (cli.durability == "transient_local") {
    qos.transient_local();
  } else {
    qos.durability_volatile();
  }
  if (cli.deadline_ms > 0) {
    qos.deadline(rclcpp::Duration::from_seconds(static_cast<double>(cli.deadline_ms) / 1000.0));
  }
  return qos;
}

}  // namespace

int main(int argc, char * argv[])
{
  std::vector<char *> args;
  Cli cli = parse_args(argc, argv, args);
  const int args_len = static_cast<int>(args.size());
  args.push_back(nullptr);

  // The validation script greps for this line, so keep the format stable.
  printf(
    "NODE_CONFIG role=%s reliability=%s depth=%d keep_all=%d durability=%s deadline_ms=%d "
    "period_ms=%d\n",
    cli.role.c_str(), cli.reliability.c_str(), cli.depth, cli.keep_all ? 1 : 0,
    cli.durability.c_str(), cli.deadline_ms, cli.period_ms);
  fflush(stdout);

  rclcpp::init(args_len, args.data());

  auto node_options = rclcpp::NodeOptions().use_intra_process_comms(true);
  auto executor = rclcpp::experimental::executors::EventsExecutor();

  const rclcpp::QoS qos = make_qos(cli);

  // Only the nodes matching the requested role are created; the rest of the
  // process stays idle so several processes can be started side by side.
  std::vector<std::unique_ptr<zigros_examples::Publisher>> publishers;
  std::vector<std::unique_ptr<zigros_examples::Subscription>> subscriptions;
  std::vector<std::unique_ptr<zigros_examples::Service>> services;

  if (cli.role == "all" || cli.role == "talker") {
    publishers.push_back(
      std::make_unique<zigros_examples::Publisher>(node_options, qos, cli.period_ms));
    executor.add_node(publishers.back()->node_.get_node_base_interface());
  }
  if (cli.role == "all" || cli.role == "listener") {
    subscriptions.push_back(
      std::make_unique<zigros_examples::Subscription>(node_options, qos, cli.report_qos_events));
    executor.add_node(subscriptions.back()->node_.get_node_base_interface());
  }
  if (cli.role == "all" || cli.role == "service") {
    services.push_back(std::make_unique<zigros_examples::Service>(node_options));
    executor.add_node(services.back()->node_.get_node_base_interface());
  }

  executor.spin();

  rclcpp::shutdown();
}

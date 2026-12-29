"""Workload definitions shared by the launcher and the offline result checker."""
from collections import Counter
import re

# Bump when the generated workload/transport template changes in a way that
# makes older `transport.xml` files incompatible with the current verifier.
TEMPLATE_VERSION = 2


def parse_size(text):
    match = re.fullmatch(r'(\d+)([km]?)(?:i?b)?', text.lower())
    if not match:
        raise ValueError('use bytes or a binary K/M suffix, e.g. 900K')
    size = int(match[1]) * {'': 1, 'k': 1024, 'm': 1048576}[match[2]]
    if not 64 <= size <= 4 * 1048576:
        raise ValueError('frame size must be between 64 B and 4 MiB')
    return size


def topology(config):
    """A topic is named after its producer. Sources have no inputs, sinks no output."""
    nodes = {}

    def node(name, size, rate, *inputs):
        nodes[name] = {'size': size, 'rate': rate, 'inputs': list(inputs)}

    if config['mode'] == 'ipc':
        node('source', config['size'], config['rate'])
        for i in range(config['subscribers']):
            node(f'reader_{i}', 0, 0, 'source')
        groups = [[n] for n in nodes]
    else:
        # Identical edges in both layouts. The light preset isolates process
        # lifecycle issues from bandwidth saturation on a busy test system.
        mixed = config['workload'] == 'mixed'
        node('lidar', 921600 if mixed else 4096, 10)
        node('imu', 512, 200 if mixed else 50)
        node('camera', 1280 * 720 * 3 if mixed else 8192, 30.05 if mixed else 10)
        node('cloud', 128, 0, 'lidar')
        node('estimate', 128, 0, 'imu')
        node('vision', 128, 0, 'camera')
        node('decision', 128, 0, 'cloud', 'estimate', 'vision')
        node('control', 128, 0, 'decision')
        node('chassis', 128, 0, 'control')
        node('feedback', 0, 0, 'chassis')
        for i in range(len(nodes), config['processes']):
            node(f'observer_{i}', 0, 0, 'chassis')
        count = config['processes'] if config['layout'] == 'processes' else 1
        groups = [list(nodes)[i::count] for i in range(count)]
    return nodes, groups


def specs(nodes, names):
    readers = Counter(src for item in nodes.values() for src in item['inputs'])
    result = []
    for name in names:
        item = nodes[name]
        fields = [name, str(item['size']), str(item['rate']), str(readers[name])]
        fields.extend(f"{src}={nodes[src]['size']}" for src in item['inputs'])
        result.append(':'.join(fields))
    return result


def profile(config, workers):
    # One allowed transport. UDP uses loopback unicast for discovery as well as
    # payloads. SHM is explicitly selected instead of relying on DDS fallback.
    if config['transport'] == 'udp':
        descriptor = f'''<type>UDPv4</type>
      <receiveBufferSize>4194304</receiveBufferSize>
      <maxMessageSize>65000</maxMessageSize>
      <maxInitialPeersRange>{max(8, workers + 3)}</maxInitialPeersRange>
      <interfaceWhiteList><address>127.0.0.1</address></interfaceWhiteList>'''
        discovery = '''<builtin><initialPeersList><locator><udpv4>
        <address>127.0.0.1</address>
      </udpv4></locator></initialPeersList></builtin>'''
    else:
        descriptor = '''<type>SHM</type>
      <segment_size>67108864</segment_size>
      <port_queue_capacity>1024</port_queue_capacity>'''
        discovery = ''
    return f'''<?xml version="1.0" encoding="UTF-8"?>
<profiles xmlns="http://www.eprosima.com/XMLSchemas/fastRTPS_Profiles">
  <transport_descriptors>
    <transport_descriptor>
      <transport_id>bench</transport_id>
      {descriptor}
    </transport_descriptor>
  </transport_descriptors>
  <participant profile_name="local_bench" is_default_profile="true">
    <rtps>
      {discovery}
      <userTransports><transport_id>bench</transport_id></userTransports>
      <useBuiltinTransports>false</useBuiltinTransports>
    </rtps>
  </participant>
</profiles>
'''

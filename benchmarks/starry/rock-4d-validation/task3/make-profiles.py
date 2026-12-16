from pathlib import Path
base=Path(__file__).resolve().parent
for role,own,peer in [('pc','169.254.63.129','169.254.63.130'),('board','169.254.63.130','169.254.63.129')]:
 for tag,bind,seed in [('auto',False,False),('bound',True,False),('peers',True,True),('autopeer',False,True)]:
    whitelist=f'<interfaceWhiteList><address>{own}</address></interfaceWhiteList>' if bind else ''
    init=f'<builtin><initialPeersList><locator><udpv4><address>{peer}</address><port>19660</port></udpv4></locator></initialPeersList></builtin>' if seed else ''
    xml=f'''<?xml version="1.0" encoding="UTF-8"?>
<profiles xmlns="http://www.eprosima.com/XMLSchemas/fastRTPS_Profiles">
  <transport_descriptors><transport_descriptor>
    <transport_id>r4_udp</transport_id><type>UDPv4</type>
    {whitelist}
  </transport_descriptor></transport_descriptors>
  <participant profile_name="r4" is_default_profile="true">
    <rtps>
      {init}
      <userTransports><transport_id>r4_udp</transport_id></userTransports>
      <useBuiltinTransports>false</useBuiltinTransports>
    </rtps>
  </participant>
</profiles>
'''
    (base/(role+'-'+tag+'.xml')).write_text(xml,encoding='utf-8')

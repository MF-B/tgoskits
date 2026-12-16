import os, secrets, sys, time
import rclpy
from rcl_interfaces.srv import GetParameters
from rcl_interfaces.msg import ParameterValue
from rclpy.executors import SingleThreadedExecutor
from rclpy.qos import qos_profile_services_default

role=sys.argv[1]
name='/rock4d/net_probe'
def say(*args): print('%.3f'%time.monotonic(),*args,flush=True)
instance = secrets.token_hex(8)
say('PID',os.getpid(),'role',role,'domain',os.environ.get('ROS_DOMAIN_ID'),'RMW',rclpy.get_rmw_implementation_identifier(),'instance',instance)
try:
    import netifaces as nf
    say("interfaces",[(i,[e.get("addr") for e in nf.ifaddresses(i).get(nf.AF_INET,[])]) for i in nf.interfaces()])
except Exception as e: say("netifaces",repr(e))
t0=time.monotonic()
rclpy.init(args=[])
n=rclpy.create_node("r4_"+role,enable_rosout=False,start_parameter_services=False)
ex=SingleThreadedExecutor()
ex.add_node(n)
def answer(req,res):
    if len(req.names)==1:
        res.values=[ParameterValue(type=4,string_value="ROCK4D/"+req.names[0])]
        say("REQUEST", req.names[0], "reply", res.values[0].string_value,
            "PID", os.getpid(), "instance", instance)
    return res
try:
    if role=='server':
        service=n.create_service(GetParameters,name,answer)
        say("SERVER_READY",name,'PID',os.getpid())
        while rclpy.ok(): ex.spin_once(timeout_sec=.25)
    else:
        c=n.create_client(GetParameters,name)
        start=time.monotonic()
        say("CLIENT_READY", name,'PID',os.getpid(),'init_ms',round(1000*(start-t0)))
        limit=float(sys.argv[2])
        if not c.wait_for_service(timeout_sec=12.0):
            say("DISCOVERY_TIMEOUT",round(1000*(time.monotonic()-start)))
            sys.exit(3)
        say("DISCOVERED_MS",round((time.monotonic()-start)*1000,2))
        first=time.monotonic()
        calls=success=0
        while True:
            calls+=1
            nonce=secrets.token_hex(5)+'-'+str(calls)
            t1=time.monotonic()
            say("SEND", nonce, "PID", os.getpid(), "instance", instance)
            req=GetParameters.Request(names=[nonce])
            f=c.call_async(req)
            ex.spin_until_future_complete(f,timeout_sec=3.0)
            if not f.done():
                f.cancel()
                say('CALL_TIMEOUT',nonce)
            elif (f.result() and len(f.result().values)==1
                  and f.result().values[0].type == 4
                  and f.result().values[0].string_value=='ROCK4D/'+nonce):
                success+=1
                say('RESPONSE_OK',nonce,'ms',round((time.monotonic()-t1)*1000,2),
                    'PID',os.getpid(),'instance',instance,'reply',f.result().values[0].string_value)
            else:
                say('INVALID_RESPONSE', nonce, repr(f.result()))
                sys.exit(5)
            if (limit<=0 and calls>=3) or (limit>0 and time.monotonic()-first>=limit): break
            ex.spin_once(timeout_sec=.25)
            time.sleep(.95 if limit>0 else .2)
        say("SUMMARY",success,calls)
        if success<3: sys.exit(4)
except (KeyboardInterrupt,rclpy.executors.ExternalShutdownException):
    pass
finally:
    ex.remove_node(n)
    n.destroy_node()
    if rclpy.ok(): rclpy.shutdown()

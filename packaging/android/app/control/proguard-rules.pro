# Keep JNI native bridge entry points for liboxidecontrol.so
-keep class com.oxideswarm.control.bridge.OxideControlBridge {
    native <methods>;
}

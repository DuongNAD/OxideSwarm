package com.oxideswarm.control

import android.os.Bundle
import android.view.WindowManager
import androidx.appcompat.app.AppCompatActivity
import com.oxideswarm.control.databinding.ActivityControlMainBinding

/**
 * Single launcher activity for OxideSwarm Control (design 0130a §1 & §5).
 *
 * Sets `FLAG_SECURE` before drawing and deliberately reads no data from the launch `Intent`.
 * Screens for Pairing, Cluster, Requests, Members, and This phone attach here in CT3-c/CT3-d.
 */
class ControlMainActivity : AppCompatActivity() {
    private lateinit var binding: ActivityControlMainBinding

    override fun onCreate(savedInstanceState: Bundle?) {
        super.onCreate(savedInstanceState)
        window.addFlags(WindowManager.LayoutParams.FLAG_SECURE)
        binding = ActivityControlMainBinding.inflate(layoutInflater)
        setContentView(binding.root)
    }
}

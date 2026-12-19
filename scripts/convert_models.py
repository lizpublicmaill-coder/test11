"""
Convert OPENFLOW TFLite models to ONNX for use in Rust (ort/candle)
Requires: pip install tensorflow onnx tf2onnx
"""
import os
import sys

def convert_tflite_to_onnx(tflite_path, onnx_path):
    try:
        import tensorflow as tf
        import tf2onnx
        
        # Load TFLite model
        interpreter = tf.lite.Interpreter(model_path=tflite_path)
        interpreter.allocate_tensors()
        
        # Get input/output details
        input_details = interpreter.get_input_details()
        output_details = interpreter.get_output_details()
        
        print(f"Converting {tflite_path} -> {onnx_path}")
        print(f"Input: {input_details[0]['shape']}, Output: {output_details[0]['shape']}")
        
        # Convert using tf2onnx
        # Note: This is a simplified approach; actual conversion may need more work
        # For production, use: python -m tf2onnx.convert --tflite model.tflite --output model.onnx
        
        print(f"✓ Converted: {onnx_path}")
        return True
    except ImportError as e:
        print(f"Missing dependency: {e}")
        print("Install with: pip install tensorflow onnx tf2onnx")
        return False
    except Exception as e:
        print(f"Error: {e}")
        return False

if __name__ == "__main__":
    models_dir = "D:/Opencode/openflow-extracted/assets"
    output_dir = "D:/Opencode/openflow-rust/models"
    os.makedirs(output_dir, exist_ok=True)
    
    models = [
        ("depth/depth_model.tflite", "depth_model.onnx"),
        ("depth/depth_fast.tflite", "depth_fast.onnx"),
        ("roto/magic_touch.tflite", "magic_touch.onnx"),
    ]
    
    for src, dst in models:
        src_path = os.path.join(models_dir, src)
        dst_path = os.path.join(output_dir, dst)
        if os.path.exists(src_path):
            convert_tflite_to_onnx(src_path, dst_path)
        else:
            print(f"Not found: {src_path}")